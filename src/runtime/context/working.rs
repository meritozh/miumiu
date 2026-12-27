//! Per-run working-context projection and dispatch telemetry.
//! Canonical bodies remain in MMDB; this module stores only role-tagged pins,
//! eight recent revisions per run, and content-free token telemetry.
use super::*;
use crate::daemon::protocol::{WorkingContextView, WorkingDispatchView};
use crate::runtime::conversation::ConversationDisposition;
use crate::runtime::run::{RunEngine, RunKind};
use anyhow::{ensure, Context as _, Result};
use miumiu_contracts::working_context::{Boundary, Milestone as M, RunSnapshot, WorkingView};
use mmdb::context::{ContextAccess, RecordBody, MAX_CONTEXT_SOURCES};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{self, Write},
    sync::atomic::Ordering,
    time::Instant,
};

pub(super) const NS: &str = "miumiu.working-context.v1";
const SCHEMA: u32 = 1;
const REVISIONS: u64 = 8;
const MAX_RECENT: usize = 8;
const CANDIDATE_MAX_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DispatchStatus {
    InFlight,
    OutcomeUnknown,
    Succeeded,
    Failed,
    Cancelled,
    BudgetExceeded,
    Interrupted,
}

impl DispatchStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::InFlight => "in_flight",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::BudgetExceeded => "budget_exceeded",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct StoredDispatch {
    generation: OperationId,
    view: WorkingDispatchView,
}

struct CountingWriter(usize);
impl Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serialized_len(value: &(impl Serialize + ?Sized)) -> Result<usize> {
    let mut counter = CountingWriter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

pub(crate) struct DispatchObservation {
    state: Arc<StateStore>,
    dispatch_key: String,
    generation: OperationId,
    iteration: u64,
    started: Instant,
    ttft_ms: Option<u64>,
    estimated_input_tokens: u64,
    candidate_delta_tokens: Option<i64>,
    settled: bool,
}

impl DispatchObservation {
    #[cfg(test)]
    pub(crate) fn candidate_delta_tokens(&self) -> Option<i64> {
        self.candidate_delta_tokens
    }

    pub(crate) fn mark_first_token(&mut self) {
        self.ttft_ms
            .get_or_insert_with(|| self.started.elapsed().as_millis() as u64);
    }

    pub(crate) fn finish(mut self, status: DispatchStatus, provider_usage: Option<Value>) {
        self.submit(status, provider_usage);
    }

    fn submit(&mut self, status: DispatchStatus, usage: Option<Value>) {
        if self.settled {
            return;
        }
        self.settled = true;
        let latency_ms = self.started.elapsed().as_millis() as u64;
        let u_num = |k: &str| usage.as_ref().and_then(|u| u.get(k)).and_then(Value::as_u64);
        let input_tokens = u_num("input_tokens");
        let output_tokens = u_num("output_tokens");
        let cached_input_tokens = u_num("cached_input_tokens");
        let cache_write_tokens = u_num("cache_write_tokens");
        let cache_status = match cached_input_tokens {
            Some(0) => "miss",
            Some(_) => "hit",
            None => "not_reported",
        };
        tracing::info!(
            target: "miumiu::model",
            iteration = self.iteration,
            status = status.as_str(),
            ttft_ms = self.ttft_ms,
            latency_ms = Some(latency_ms),
            input_tokens,
            output_tokens,
            cached_input_tokens,
            cache_write_tokens,
            cache_status,
            shadow_delta_tokens = self.candidate_delta_tokens,
            "model dispatch settled"
        );
        let stored = StoredDispatch {
            generation: self.generation,
            view: WorkingDispatchView {
                status: status.as_str().to_owned(),
                estimated_input_tokens: self.estimated_input_tokens,
                provider_input_tokens: input_tokens,
                cached_input_tokens,
                cache_write_tokens,
                ttft_ms: self.ttft_ms,
                candidate_delta_tokens: self.candidate_delta_tokens,
            },
        };
        if let Err(error) = serde_json::to_value(stored)
            .map_err(anyhow::Error::from)
            .and_then(|value| Ok(self.state.put(NS, &self.dispatch_key, value)?))
        {
            tracing::warn!(error = %error, "unable to persist dispatch outcome");
        }
    }
}

impl Drop for DispatchObservation {
    fn drop(&mut self) {
        self.submit(DispatchStatus::Interrupted, None);
    }
}

fn working_identity(db: &Database, access: &ContextAccess) -> Result<String> {
    let run = access.run.as_deref().context("working context requires a run")?;
    let session = access.session.as_deref().context("working context requires a session")?;
    let _ = db.context(access.clone())?;
    Ok(format!(
        "{}/{}",
        db.era_id().as_ulid(),
        blake3::hash(&serde_json::to_vec(&(&access.owner, session, run))?).to_hex()
    ))
}

fn check_snapshot(db: &Database, snapshot: &RunSnapshot, access: &ContextAccess) -> Result<()> {
    ensure!(snapshot.schema == SCHEMA && snapshot.revision > 0, "unsupported working-context revision");
    ensure!(
        snapshot.era == db.era_id()
            && Some(&snapshot.run_id) == access.run.as_ref()
            && Some(&snapshot.session) == access.session.as_ref(),
        "working-context identity mismatch"
    );
    ensure!(
        snapshot.recent.len() <= MAX_RECENT && snapshot.pins().len() <= MAX_CONTEXT_SOURCES,
        "working-context source budget exceeded"
    );
    Ok(())
}

fn resolve_snapshot(db: &Database, access: &ContextAccess, snapshot: RunSnapshot) -> Result<WorkingView> {
    let ctx = db.context(access.clone())?;
    let confirmed_checkpoint = match &snapshot.checkpoint {
        Some(pin) => match ctx.read(pin)?.body {
            RecordBody::Checkpoint(body) => Some(serde_json::from_value(body)?),
            _ => anyhow::bail!("expected a saved task checkpoint"),
        },
        None => None,
    };
    ctx.validate_current(&snapshot.pins(), Some(mmdb::now_ms()))?;
    Ok(WorkingView { snapshot, confirmed_checkpoint })
}

pub(super) fn load_snapshot(
    db: &Database,
    state: &StateStore,
    access: &ContextAccess,
    revision: Option<u64>,
) -> Result<Option<RunSnapshot>> {
    let prefix = working_identity(db, access)?;
    let key = match revision {
        Some(rev) => format!("{prefix}/revision/{}", rev % REVISIONS),
        None => format!("{prefix}/head"),
    };
    let Some(entry) = state.get(NS, key)? else {
        return Ok(None);
    };
    let snapshot: RunSnapshot = serde_json::from_value(entry.value)?;
    check_snapshot(db, &snapshot, access)?;
    if revision.is_some_and(|rev| rev != snapshot.revision) {
        return Ok(None);
    }
    db.context(access.clone())?.validate_current(&snapshot.pins(), Some(mmdb::now_ms()))?;
    Ok(Some(snapshot))
}

pub(super) fn apply_boundary(
    db: &Database,
    state: &StateStore,
    access: &ContextAccess,
    boundary: Boundary,
) -> Result<()> {
    let prefix = working_identity(db, access)?;
    let ctx = db.context(access.clone())?;
    let head_key = format!("{prefix}/head");
    for _ in 0..8 {
        let head = state.get(NS, &head_key)?;
        let old = head
            .as_ref()
            .map(|e| serde_json::from_value::<RunSnapshot>(e.value.clone()))
            .transpose()?;
        if let Some(old) = &old {
            check_snapshot(db, old, access)?;
        }
        let mut next = match (&boundary, &old) {
            (Boundary::Start { original, goal, constraints }, None) => RunSnapshot {
                schema: SCHEMA,
                revision: 0,
                era: db.era_id(),
                run_id: access.run.clone().unwrap(),
                session: access.session.clone().unwrap(),
                original: original.clone(),
                goal: goal.clone(),
                constraints: constraints.clone(),
                checkpoint: None,
                selected_sources: Vec::new(),
                omitted_sources: 0,
                recent: Vec::new(),
            },
            (_, Some(old)) => old.clone(),
            _ => anyhow::bail!("working-context start missing"),
        };
        let fresh = match &boundary {
            Boundary::Start { original, goal, constraints } => {
                ensure!(
                    &next.original == original && &next.goal == goal && &next.constraints == constraints,
                    "run input changed"
                );
                original
            }
            Boundary::Selection { original, sources } => {
                ensure!(original == &next.original, "wrong run input");
                let unique = sources.iter().collect::<BTreeSet<_>>();
                let remaining = MAX_CONTEXT_SOURCES.saturating_sub(next.constraints.len() + MAX_RECENT + 3).min(16);
                next.selected_sources = unique.iter().take(remaining).map(|p| (*p).clone()).collect();
                next.omitted_sources = unique.len().saturating_sub(remaining);
                original
            }
            Boundary::Checkpoint(pin) => {
                next.checkpoint = Some(pin.clone());
                pin
            }
            Boundary::Event(event) => {
                match next.recent.binary_search_by_key(&event.sequence, |item| item.sequence) {
                    Ok(index) => {
                        ensure!(next.recent[index] == *event, "history sequence conflict");
                        return Ok(());
                    }
                    Err(0) if next.recent.len() == MAX_RECENT => return Ok(()),
                    Err(index) => next.recent.insert(index, event.clone()),
                }
                if next.recent.len() > MAX_RECENT {
                    next.recent.remove(0);
                }
                &event.pin
            }
        };
        let header = ctx.inspect_header(fresh)?;
        ensure!(
            header.provenance.run == access.run && header.provenance.session == access.session,
            "source belongs to another run"
        );
        if let Boundary::Event(e) = &boundary {
            ensure!(
                header.history.as_ref().is_some_and(|h| h.sequence == e.sequence),
                "event does not reference the committed history position"
            );
        }
        if let Boundary::Checkpoint(_) = &boundary {
            ensure!(header.checkpoint.is_some(), "expected a saved checkpoint");
            if let Some(prev) = old.as_ref().and_then(|s| s.checkpoint.as_ref()) {
                let prev = ctx.inspect_header(prev)?;
                if prev.checkpoint.as_ref().map(|c| c.window) > header.checkpoint.as_ref().map(|c| c.window) {
                    return Ok(());
                }
            }
        }
        if old.as_ref() == Some(&next) {
            return Ok(());
        }
        next.revision = next.revision.checked_add(1).context("working-context revision exhausted")?;
        check_snapshot(db, &next, access)?;
        let pins = next.pins();
        let value = serde_json::to_value(&next)?;
        let writes = vec![
            StateMutation::Put {
                key: head_key.as_bytes().to_vec(),
                value: value.clone(),
                expected_revision: Some(head.as_ref().map_or(0, |e| e.revision)),
            },
            StateMutation::Put {
                key: format!("{prefix}/revision/{}", next.revision % REVISIONS).into_bytes(),
                value,
                expected_revision: None,
            },
        ];
        let _guard = ctx.validate_current_guard(&pins, Some(mmdb::now_ms()), None)?;
        match state.apply(NS, writes) {
            Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
            result => return Ok(result?),
        }
    }
    anyhow::bail!("working-context CAS contention")
}

impl ContextCoordinator {
    pub(crate) fn set_shadow_planner(&self, enabled: bool) {
        self.shadow_planner.store(enabled, Ordering::Relaxed);
    }

    pub(super) async fn working_boundary(&self, run: &RunContext, boundary: Boundary) {
        let db = self.database.clone();
        let state = self.state.clone();
        let access = self.access(Some(run), Actor::System);
        if let Err(error) = self
            .blocking
            .run(move || apply_boundary(&db, &state, &access, boundary))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r)
        {
            tracing::warn!(run = %run.run_id, error = %error, "could not project committed working-context boundary");
        }
    }

    pub(crate) async fn chat_working_context(
        &self,
        session: &str,
        run: &str,
    ) -> anyhow::Result<Option<WorkingContextView>> {
        if !self.runtime.is_chat_session(session)? {
            return Ok(None);
        }
        let Some(meta) = RunEngine::new(self.runtime.clone()).get_run(run)? else {
            return Ok(None);
        };
        if meta.session_id != session
            || meta.kind != RunKind::Chat
            || meta.work.is_some()
            || meta.parent_run_id.is_some()
        {
            return Ok(None);
        }
        let index = self.session_reader(session).await?;
        let Some(turn) = index.find(run).await? else {
            return Ok(None);
        };
        if turn.disposition != ConversationDisposition::Visible {
            return Ok(None);
        }
        let epoch = self.availability_epoch().await?;
        let mut access = self.access(None, Actor::System);
        access.run = Some(run.into());
        access.session = Some(session.into());
        access.agent = Some(meta.profile_id);
        let db = self.database.clone();
        let state = self.state.clone();
        let runtime = self.runtime.clone();
        let generation = self.dispatch_generation;
        let view = self
            .blocking
            .run(move || -> anyhow::Result<Option<WorkingContextView>> {
                let Some(snapshot) = load_snapshot(&db, &state, &access, None)? else {
                    return Ok(None);
                };
                let working = resolve_snapshot(&db, &access, snapshot)?;
                let snapshot = working.snapshot;
                let ctx = db.context(access.clone())?;
                let original = ctx.inspect_header(&snapshot.original)?;
                anyhow::ensure!(
                    original.provenance.run == access.run
                        && original.history.as_ref().is_some_and(|h| {
                            Some(&h.session) == access.session.as_ref()
                                && h.kind == HistoryKind::UserMessage
                        }),
                    "working context has no chat original"
                );
                let summary = if let Some(pin) = &snapshot.checkpoint {
                    if !chat_sources(&ctx, pin, &access, &runtime)? {
                        return Ok(None);
                    }
                    working.confirmed_checkpoint
                } else {
                    None
                };
                let prefix = working_identity(&db, &access)?;
                let latest_dispatch = state
                    .get(NS, format!("{prefix}/dispatch"))?
                    .map(|e| serde_json::from_value::<StoredDispatch>(e.value))
                    .transpose()?
                    .map(|mut d| {
                        if d.view.status == "in_flight" && d.generation != generation {
                            d.view.status = "outcome_unknown".into();
                        }
                        d.view
                    });
                let mut progress = summary.as_ref().map(|s| bounded_lines(&s.progress)).unwrap_or_default();
                for event in &snapshot.recent {
                    let label = match event.kind {
                        M::ToolSucceeded => "工具已完成",
                        M::ToolRejected => "工具调用已拒绝",
                        M::ToolFailed => "工具调用失败",
                        M::EffectUnknown => "工具执行结果待核实",
                        M::Progress => "执行进度已保存",
                        M::Finished => "模型轮次已结束",
                        M::Failed => "模型轮次出错",
                    };
                    progress.push(format!("#{} {label}", event.sequence));
                }
                Ok(Some(WorkingContextView {
                    run_id: snapshot.run_id.clone(),
                    revision: snapshot.revision,
                    goal: summary.as_ref().map(|s| bounded(&s.goal)),
                    constraints: summary.as_ref().map(|s| bounded_lines(&s.constraints)).unwrap_or_default(),
                    plan: summary.as_ref().map(|s| vec![bounded(&s.next_step)]).unwrap_or_default(),
                    source_count: snapshot.source_count(),
                    progress,
                    latest_dispatch,
                }))
            })
            .await?;
        let view = match view {
            Ok(view) => view,
            Err(err)
                if super::recovery::unavailable(&err)
                    || matches!(
                        err.downcast_ref::<ContextError>(),
                        Some(ContextError::AccessDenied | ContextError::NotFound(_))
                    ) =>
            {
                None
            }
            Err(err) => return Err(err),
        };
        if !index.current().await? || epoch != self.availability_epoch().await? {
            return Ok(None);
        }
        Ok(view)
    }

    /// Follow dependencies before exporting a visible chat message. A chat can
    /// contain text derived from a private Work, memory, or another session.
    pub(crate) async fn can_export_chat(
        &self,
        run: &RunContext,
        root: RecordPin,
    ) -> anyhow::Result<bool> {
        let access = self.access(Some(run), Actor::Assistant);
        let db = self.database.clone();
        let runtime = self.runtime.clone();
        self.blocking
            .run(move || -> anyhow::Result<bool> {
                let ctx = db.context(access.clone())?;
                chat_sources(&ctx, &root, &access, &runtime)
            })
            .await?
    }
}

fn chat_sources(
    ctx: &ContextStore<'_>,
    root: &RecordPin,
    access: &ContextAccess,
    runtime: &Arc<RuntimeStore>,
) -> anyhow::Result<bool> {
    let mut pending = vec![root.clone()];
    let mut seen = BTreeSet::new();
    let runs = RunEngine::new(runtime.clone());
    let mut checked_runs = BTreeSet::new();
    while let Some(pin) = pending.pop() {
        if !seen.insert(pin.clone()) {
            continue;
        }
        if seen.len() > 256 {
            return Ok(false);
        }
        let h = ctx.inspect_header(&pin)?;
        if h.provenance.session != access.session {
            return Ok(false);
        }
        let Some(id) = h.provenance.run.as_deref() else {
            return Ok(false);
        };
        if checked_runs.insert(id.to_owned()) {
            let Some(run) = runs.get_run(id)? else {
                return Ok(false);
            };
            if Some(&run.session_id) != access.session.as_ref()
                || run.kind != RunKind::Chat
                || run.work.is_some()
                || run.parent_run_id.is_some()
            {
                return Ok(false);
            }
        }
        pending.extend(h.sources);
    }
    Ok(true)
}

fn bounded(text: &str) -> String {
    text.chars().take(512).collect()
}

fn bounded_lines(lines: &[String]) -> Vec<String> {
    lines.iter().take(12).map(|line| bounded(line)).collect()
}

impl ContextTurn {
    pub(crate) async fn observe_model_dispatch(
        &self,
        iteration: u64,
        system: Option<&str>,
        history: &[miumiu_contracts::model::ModelMessage],
        tools: &[miumiu_contracts::model::ModelToolDefinition],
        _input_budget: usize,
    ) -> Option<DispatchObservation> {
        let tool_bytes = serialized_len(tools).ok()?;
        let history_bytes = serialized_len(history).ok()?;
        let system_tool_bytes = tool_bytes.saturating_add(system.unwrap_or_default().len());
        let estimated_tokens =
            super::window::estimate_window_tokens(system_tool_bytes, history_bytes, history.len())
                as u64;
        let db = self.coordinator.database.clone();
        let state = self.coordinator.state.clone();
        let generation = self.coordinator.dispatch_generation;
        let shadow = self.coordinator.shadow_planner.load(Ordering::Relaxed);
        let access = self.coordinator.access(Some(&self.run), Actor::System);
        let shadow_legacy_tokens = if shadow && self.run.topic_id.is_some() {
            self.coordinator
                .restore_available_window(
                    &self.run.session_id,
                    super::recovery::MAX_RESTORE_BYTES,
                    None,
                    None,
                    None,
                )
                .await
                .ok()
                .and_then(|legacy| {
                    let legacy_bytes = serialized_len(&legacy).ok()?;
                    Some(super::window::estimate_window_tokens(
                        system_tool_bytes,
                        legacy_bytes,
                        legacy.len(),
                    ) as u64)
                })
        } else {
            None
        };
        match self
            .coordinator
            .blocking
            .run(move || -> Result<DispatchObservation> {
                let prefix = working_identity(&db, &access)?;
                let dispatch_key = format!("{prefix}/dispatch");
                let candidate_delta_tokens = if let Some(legacy_tokens) = shadow_legacy_tokens {
                    Some(
                        (i128::from(estimated_tokens) - i128::from(legacy_tokens))
                            .clamp(i64::MIN.into(), i64::MAX.into())
                            as i64,
                    )
                } else if shadow {
                    load_snapshot(&db, &state, &access, None)
                        .and_then(|opt| {
                            opt.map(|snap| -> Result<i64> {
                                let resolved = resolve_snapshot(&db, &access, snap.clone())?;
                                let payload = serde_json::to_string(&serde_json::json!({
                                    "goal": snap.goal,
                                    "constraints": snap.constraints,
                                    "request": snap.original,
                                    "checkpoint": snap.checkpoint,
                                    "confirmed_summary": resolved.confirmed_checkpoint,
                                    "progress_and_sources": snap.recent,
                                    "selected_sources": snap.selected_sources,
                                    "omitted_sources": snap.omitted_sources,
                                }))?;
                                ensure!(payload.len() <= CANDIDATE_MAX_BYTES, "shadow projection exceeds its byte budget");
                                let candidate_bytes =
                                    serialized_len(&[miumiu_contracts::model::ModelMessage::user(payload)])?;
                                let candidate_tokens = super::window::estimate_window_tokens(
                                    system_tool_bytes,
                                    candidate_bytes,
                                    1,
                                ) as u64;
                                Ok((i128::from(candidate_tokens) - i128::from(estimated_tokens))
                                    .clamp(i64::MIN.into(), i64::MAX.into()) as i64)
                            })
                            .transpose()
                        })
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let stored = StoredDispatch {
                    generation,
                    view: WorkingDispatchView {
                        status: DispatchStatus::InFlight.as_str().to_owned(),
                        estimated_input_tokens: estimated_tokens,
                        provider_input_tokens: None,
                        cached_input_tokens: None,
                        cache_write_tokens: None,
                        ttft_ms: None,
                        candidate_delta_tokens,
                    },
                };
                state.put(NS, &dispatch_key, serde_json::to_value(stored)?)?;
                Ok(DispatchObservation {
                    state,
                    dispatch_key,
                    generation,
                    iteration,
                    started: Instant::now(),
                    ttft_ms: None,
                    estimated_input_tokens: estimated_tokens,
                    candidate_delta_tokens,
                    settled: false,
                })
            })
            .await
        {
            Ok(Ok(obs)) => Some(obs),
            result => {
                tracing::warn!(failed_join = result.is_err(), "dispatch observation unavailable");
                None
            }
        }
    }
}
