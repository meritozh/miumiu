//! Authenticated daemon projection. Driver locators, raw transcripts and the
//! dispatch scope stay with the owner of the attempt.
use crate::{
    harness::{ledger::*, HarnessSelection, RoutingDecision},
    runtime::{chat_requests, chat_runtime::Runtime, conversation::ConversationDisposition},
};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::{get, post},
    Json, Router,
};
use futures::stream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::VecDeque, convert::Infallible, sync::Arc, time::Duration};

pub(super) fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/v1/harness/candidates", post(candidates))
        .route("/v1/harness/metrics", get(metrics))
        .route("/v1/harness/profiles", get(profiles).post(save_profile))
        .route(
            "/v1/sessions/{session}/harness",
            get(session_view).post(prefer),
        )
        .route("/v1/sessions/{session}/receipts/{message}", get(receipt))
        .route("/v1/harness/runs/{run}", get(run_view))
        .route("/v1/harness/runs/{run}/events", get(events))
        .route("/v1/harness/runs/{run}/stream", get(subscribe))
        .route("/v1/harness/attempts/control", post(control))
        .route("/v1/harness/attempts/observe", post(observe))
        .route("/v1/harness/attempts/show", post(attempt_view))
        .route("/v1/harness/artifacts/read", post(artifact))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessRunView {
    #[serde(default)]
    pub grants: Option<HarnessGrantView>,
    pub run_id: String,
    pub cursor: u64,
    pub decision: Option<RoutingDecision>,
    pub key: Option<AttemptKey>,
    pub control_revision: u64,
    pub phase: String,
    pub previous: Option<AttemptKey>,
    #[serde(default)]
    pub usage: Option<crate::agent::types::TokenUsage>,
    #[serde(default)]
    pub completed_effects: u64,
    #[serde(default)]
    pub recent_effects: Vec<EffectReceipt>,
    #[serde(default)]
    pub work_report_applicable: Option<bool>,
    pub approvals: Vec<Approval>,
    pub pending_actions: Vec<String>,
    pub artifacts: Vec<ArtifactRef>,
    pub handoff: Option<Handoff>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HarnessGrantView {
    pub read_only: bool,
    pub approve_writes: bool,
    pub disclose_history: bool,
    pub disclose_preferences: bool,
    pub checkout_revision: Option<String>,
    pub workspace: Option<std::path::PathBuf>,
}
impl HarnessRunView {
    fn admitted(run_id: String) -> Self {
        Self {
            run_id,
            phase: "accepted".into(),
            grants: None,
            cursor: 0,
            control_revision: 0,
            key: None,
            previous: None,
            usage: None,
            completed_effects: 0,
            recent_effects: vec![],
            work_report_applicable: None,
            decision: None,
            approvals: vec![],
            pending_actions: vec![],
            artifacts: vec![],
            handoff: None,
        }
    }
    pub fn executor(&self) -> Option<&str> {
        self.decision.as_ref()?.selected.as_deref()
    }
    pub fn status(&self) -> &str {
        if self.phase == "running"
            && self
                .approvals
                .iter()
                .any(|a| a.phase == ApprovalPhase::Pending)
        {
            return "等待审批";
        }
        match self.phase.as_str() {
            "accepted" => "已接纳",
            "dispatching" => "派发中",
            "running" => "执行器已接单",
            "stopping" => "正在停止",
            "needs_reconciliation" => "待核实",
            "blocked" => "准入受阻",
            "settled" => "已结算",
            "cancelled" => "已取消",
            "failed" => "执行失败",
            phase => phase,
        }
    }
    pub(super) fn project(view: RunSnapshot) -> anyhow::Result<Self> {
        let mut result = Self::admitted(view.run_id);
        result.cursor = view.last_cursor;
        if let Some(a) = view.current {
            result.phase = serde_json::from_value(serde_json::to_value(a.phase)?)?;
            result.decision = Some(serde_json::from_value(a.decision)?);
            result.grants = Some(serde_json::from_value(a.scope)?);
            result.key = Some(a.key);
            result.previous = a.previous;
            result.control_revision = a.control_revision;
            result.usage = a
                .report
                .as_ref()
                .and_then(|r| r.get("usage"))
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()?;
            if let Some(usage) = &mut result.usage {
                usage.provider_raw = None;
            }
            result.completed_effects = a.completed_effects;
            result.recent_effects = a.recent_effects;
            result.work_report_applicable = a.work_report_applicable;
            result.approvals = a.approvals;
            result.pending_actions = a.pending_actions;
            result.artifacts = a.artifacts;
            result.handoff = a.handoff;
        }
        if let Some(reason) = view.blocked {
            result.phase = "blocked".into();
            result.decision = Some(serde_json::from_value(reason)?);
        }
        Ok(result)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionHarnessView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<miumiu_contracts::agent_event::HarnessDraft>,
    pub preference: Option<String>,
    pub latest: Option<HarnessRunView>,
    #[serde(default)]
    pub queued_request: Option<crate::harness::inbox::InputReceipt>,
}

impl SessionHarnessView {
    pub(crate) fn draft_preview(
        &self,
        turns: &[crate::runtime::conversation::ConversationTurnRecord],
    ) -> Option<String> {
        use crate::runtime::conversation::{
            ConversationDisposition, ConversationItemContent, ConversationStatus,
        };
        let draft = self.draft.as_ref()?;
        let run = self.latest.as_ref()?;
        if run.key.as_ref() != Some(&draft.key)
            || run.phase != "running"
            || draft.base_cursor > run.cursor
        {
            return None;
        }
        let turn = turns.iter().find(|t| t.run_id == draft.key.run_id)?;
        if turn.status!=ConversationStatus::Running || turn.disposition!=ConversationDisposition::Visible ||
            turn.items.iter().any(|i| matches!(&i.content,ConversationItemContent::AssistantMessage{text} if !text.is_empty())) {return None;}
        let preview: String = draft
            .text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let preview = preview.trim();
        if preview.is_empty() {
            return None;
        }
        let tail = preview
            .char_indices()
            .rev()
            .nth(159)
            .map(|(start, _)| start)
            .unwrap_or(0);
        Some(format!(
            "执行器草稿 · {}{}",
            if draft.truncated || tail > 0 {
                "…"
            } else {
                ""
            },
            &preview[tail..]
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preference {
    profile: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundCommand {
    pub key: AttemptKey,
    pub command: ControlCommand,
}

impl BoundCommand {
    pub(crate) fn observed(key: AttemptKey, control_revision: u64, action: ControlAction) -> Self {
        let bytes = serde_json::to_vec(&(&key, control_revision, &action))
            .expect("control request consists of serializable fields");
        let command_id = blake3::hash(&bytes).to_hex().to_string();
        Self {
            key,
            command: ControlCommand {
                command_id,
                control_revision,
                action,
            },
        }
    }
}

fn fail(code: StatusCode, reason: &str) -> Response {
    (code, Json(json!({"error":reason}))).into_response()
}
fn internal(error: anyhow::Error) -> Response {
    tracing::error!(error = %error, "harness projection failed");
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "harness storage unavailable",
    )
}
async fn profiles(State(runtime): State<Arc<Runtime>>) -> Response {
    match runtime.harness().profiles() {
        Ok(profiles) => Json(profiles).into_response(),
        Err(error) => internal(error),
    }
}

async fn save_profile(
    State(runtime): State<Arc<Runtime>>,
    Json(profile): Json<crate::harness::HarnessProfile>,
) -> Response {
    match runtime.harness().save_profile(profile) {
        Ok(profile) => Json(profile).into_response(),
        Err(error) => fail(StatusCode::CONFLICT, &error.to_string()),
    }
}

async fn metrics(State(runtime): State<Arc<Runtime>>) -> Response {
    match runtime.harness().ledger().metrics() {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(e) => internal(e),
    }
}
async fn candidates(
    State(runtime): State<Arc<Runtime>>,
    Json(selection): Json<HarnessSelection>,
) -> Response {
    Json(runtime.harness().candidates(&selection).await).into_response()
}
async fn prefer(
    State(runtime): State<Arc<Runtime>>,
    Path(session): Path<String>,
    Json(body): Json<Preference>,
) -> Response {
    match runtime
        .harness()
        .set_preference(&session, body.profile.as_deref())
    {
        Ok(()) => Json(json!({"profile":body.profile})).into_response(),
        Err(e) => fail(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}
async fn receipt(
    State(runtime): State<Arc<Runtime>>,
    Path((session, message)): Path<(String, String)>,
) -> Response {
    let state = runtime.store.shared_state();
    let result = (|| -> anyhow::Result<Option<Value>> {
        let input = crate::harness::inbox::receipt(&state, &session, &message)?;
        if let Some(r) = chat_requests::find(&state, &session, &message)? {
            let run = crate::runtime::run::RunEngine::new(runtime.store.clone())
                .get_run(&r.run.run_id)?;
            let attempt = runtime
                .harness()
                .ledger()
                .snapshot(&r.run.run_id)?
                .map(HarnessRunView::project)
                .transpose()?;
            let mut out = serde_json::to_value(r)?;
            out["input"] = json!(input);
            out["run_status"] = json!(run.map(|v| v.status));
            out["harness"] = json!(attempt);
            return Ok(Some(out));
        }
        Ok(input.map(|r| json!({"input":r})))
    })();
    match result {
        Ok(Some(receipt)) => Json(receipt).into_response(),
        Ok(None) => fail(StatusCode::NOT_FOUND, "receipt not found"),
        Err(e) => internal(e),
    }
}
async fn session_view(
    State(runtime): State<Arc<Runtime>>,
    Path(session): Path<String>,
) -> Response {
    match current_session(&runtime, &session) {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}
pub(super) fn current_session(
    runtime: &Runtime,
    session: &str,
) -> anyhow::Result<SessionHarnessView> {
    let preference = runtime.harness().preference(session)?;
    let state = runtime.store.shared_state();
    let accepted = chat_requests::latest(&state, session)?;
    let queued_request = accepted
        .as_ref()
        .map(|r| crate::harness::inbox::receipt(&state, session, &r.message_id))
        .transpose()?
        .flatten()
        .filter(|r| matches!(r.delivery, crate::harness::inbox::Delivery::Pending));
    let mut draft = None;
    let latest = crate::harness::inbox::latest_started(&state, session)?
        .or(accepted)
        .map(|r| {
            let snap = runtime.harness().ledger().snapshot(&r.run.run_id)?;
            draft = snap
                .as_ref()
                .and_then(|s| runtime.harness().current_draft(s));
            Ok::<_, anyhow::Error>(
                snap.map(HarnessRunView::project)
                    .transpose()?
                    .unwrap_or_else(|| HarnessRunView::admitted(r.run.run_id)),
            )
        })
        .transpose()?;
    Ok(SessionHarnessView {
        draft,
        preference,
        latest,
        queued_request,
    })
}
async fn run_view(State(runtime): State<Arc<Runtime>>, Path(run): Path<String>) -> Response {
    match runtime
        .harness()
        .ledger()
        .snapshot(&run)
        .and_then(|s| s.map(HarnessRunView::project).transpose())
    {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => fail(StatusCode::NOT_FOUND, "harness run not found"),
        Err(e) => internal(e),
    }
}
async fn attempt_view(
    State(runtime): State<Arc<Runtime>>,
    Json(key): Json<AttemptKey>,
) -> Response {
    let ledger = runtime.harness().ledger();
    let result = (|| -> anyhow::Result<Option<HarnessRunView>> {
        let Some(mut snapshot) = ledger.snapshot(&key.run_id)? else {
            return Ok(None);
        };
        let Some(attempt) = ledger.attempt(&key)? else {
            return Ok(None);
        };
        snapshot.current = Some(attempt);
        snapshot.blocked = None;
        Ok(Some(HarnessRunView::project(snapshot)?))
    })();
    match result {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => fail(StatusCode::NOT_FOUND, "attempt not found"),
        Err(e) => internal(e),
    }
}
async fn observe(State(runtime): State<Arc<Runtime>>, Json(key): Json<AttemptKey>) -> Response {
    match runtime.harness().refresh_observation(&key).await {
        Ok(phase) => Json(json!({"key":key,"phase":phase})).into_response(),
        Err(error) => fail(StatusCode::CONFLICT, &error.to_string()),
    }
}
async fn control(State(runtime): State<Arc<Runtime>>, Json(body): Json<BoundCommand>) -> Response {
    match runtime.harness().control(&body.key, &body.command).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => fail(StatusCode::CONFLICT, &e.to_string()),
    }
}
async fn artifact(State(runtime): State<Arc<Runtime>>, Json(pin): Json<ArtifactRef>) -> Response {
    let ledger = runtime.harness().ledger();
    let Some(attempt) = (match ledger.attempt(&pin.key) {
        Ok(v) => v,
        Err(e) => return internal(e),
    }) else {
        return fail(StatusCode::NOT_FOUND, "attempt not found");
    };
    if !attempt.artifacts.contains(&pin) {
        return fail(StatusCode::NOT_FOUND, "artifact revision not found");
    }
    // A child result also depends on the continued visibility of its owning turn.
    let mut owners = vec![(attempt.session_id.clone(), pin.key.run_id.clone())];
    let mut parent = attempt.scope.pointer("/parent/key").cloned();
    while let Some(parent_key) = parent {
        if owners.len() >= 8 {
            return fail(StatusCode::CONFLICT, "invalid attempt parent chain");
        }
        let key: AttemptKey = match serde_json::from_value(parent_key) {
            Ok(k) => k,
            Err(e) => return internal(e.into()),
        };
        let ancestor = match ledger.attempt(&key) {
            Ok(Some(a)) => a,
            Ok(None) => return fail(StatusCode::GONE, "parent attempt unavailable"),
            Err(e) => return internal(e),
        };
        parent = ancestor.scope.pointer("/parent/key").cloned();
        owners.push((ancestor.session_id, key.run_id));
    }
    let mut readers = Vec::new();
    for (owner, run) in owners {
        let reader = match runtime.context.session_reader(&owner).await {
            Ok(r) => r,
            Err(e) => return internal(e),
        };
        match reader.find(&run).await {
            Ok(Some(turn)) if turn.disposition == ConversationDisposition::Visible => {}
            Ok(_) => return fail(StatusCode::GONE, "artifact source no longer visible"),
            Err(e) => return internal(e),
        }
        readers.push(reader);
    }
    let sources: Vec<mmdb::context::RecordPin> = match attempt
        .scope
        .get("sources")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
    {
        Ok(pins) => pins.unwrap_or_default(),
        Err(e) => return internal(e.into()),
    };
    let mut sources = sources;
    if let Some(fact) = attempt.report.as_ref().and_then(|r| r.get("sources")) {
        let used: Vec<mmdb::context::RecordPin> = match serde_json::from_value(fact.clone()) {
            Ok(pins) => pins,
            Err(error) => return internal(error.into()),
        };
        sources.extend(used);
    }
    sources.sort();
    sources.dedup();
    let bound = pin.clone();
    let ledger = ledger.clone();
    let access = runtime
        .context
        .access(None, mmdb::native_memory::Actor::System);
    let text = match runtime
        .context
        .call(access, move |store| {
            let _sources = store.validate_current_guard(&sources, None, None)?;
            Ok(ledger.read_artifact(&bound))
        })
        .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => return internal(e),
        Err(_) => return fail(StatusCode::GONE, "artifact sources are no longer current"),
    };
    for reader in readers {
        match reader.current().await {
            Ok(true) => {}
            Ok(false) => {
                return fail(
                    StatusCode::CONFLICT,
                    "conversation visibility changed; refresh the run",
                );
            }
            Err(e) => return internal(e),
        }
    }
    Json(json!({"reference":pin,"text":text})).into_response()
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorQuery {
    after: Option<u64>,
    limit: Option<usize>,
}
fn public_event(event: AttemptEvent) -> Value {
    // Keep only host-validated fields for known protocol messages. A future
    // event can still be replayed by kind and cursor without leaking raw I/O.
    let p = &event.payload;
    let payload = match event.kind.as_str() {
        "dispatch_intent" => p
            .get("decision")
            .cloned()
            .and_then(|v| serde_json::from_value::<RoutingDecision>(v).ok())
            .map(|d| json!({"decision":d})),
        "routing_blocked" => serde_json::from_value::<RoutingDecision>(p.clone())
            .ok()
            .map(|d| json!(d)),
        "artifact_committed" => serde_json::from_value::<ArtifactRef>(p.clone())
            .ok()
            .map(|v| json!(v)),
        "approval_requested" => serde_json::from_value::<Approval>(p.clone())
            .ok()
            .map(|v| json!(v)),
        "control_receipt" => p
            .get("receipt")
            .cloned()
            .and_then(|v| serde_json::from_value::<ControlReceipt>(v).ok())
            .map(|v| json!(v)),
        "attempt_outcome" => Some(
            json!({"phase":p.get("phase"),"artifacts":p.get("artifacts"),"pending_actions":p.get("pending_actions")}),
        ),
        "action_receipt" => Some(
            json!({"id":p.get("id"),"outcome":p.pointer("/receipt/outcome")
            .and_then(|v|serde_json::from_value::<crate::tools::types::ToolOutcome>(v.clone()).ok())}),
        ),
        "action_intent" => Some(json!({"id":p.get("id"),"digest":p.get("digest")})),
        _ => None,
    };
    json!({"cursor":event.cursor,"run_id":event.run_id,"key":event.key,"kind":event.kind,"at_ms":event.at_ms,"payload":payload})
}
async fn events(
    State(runtime): State<Arc<Runtime>>,
    Path(run): Path<String>,
    Query(q): Query<CursorQuery>,
) -> Response {
    let ledger = runtime.harness().ledger();
    match ledger.snapshot(&run) {
        Ok(None) => return fail(StatusCode::NOT_FOUND, "harness run not found"),
        Ok(Some(s)) if q.after.unwrap_or(0) > s.last_cursor => {
            return fail(StatusCode::CONFLICT, "cursor is ahead of run");
        }
        Ok(Some(_)) => {}
        Err(e) => return internal(e),
    }
    match ledger.events(
        &run,
        q.after.unwrap_or(0),
        q.limit.unwrap_or(64).clamp(1, 256),
    ) {
        Ok(rows) => Json(rows.into_iter().map(public_event).collect::<Vec<_>>()).into_response(),
        Err(e) => internal(e),
    }
}
async fn subscribe(
    State(runtime): State<Arc<Runtime>>,
    Path(run): Path<String>,
    Query(q): Query<CursorQuery>,
    headers: HeaderMap,
) -> Response {
    let last = headers
        .get("last-event-id")
        .map(|v| v.to_str().ok().and_then(|s| s.parse::<u64>().ok()));
    if last == Some(None) {
        return fail(StatusCode::BAD_REQUEST, "invalid Last-Event-ID");
    }
    let cursor = last.flatten().or(q.after).unwrap_or(0);
    let ledger = runtime.harness().ledger().clone();
    match ledger.snapshot(&run) {
        Ok(Some(snapshot)) if cursor <= snapshot.last_cursor => {}
        Ok(Some(_)) => {
            return fail(
                StatusCode::CONFLICT,
                "cursor is ahead of the durable run; reload snapshot",
            );
        }
        Ok(None) => return fail(StatusCode::NOT_FOUND, "harness run not found"),
        Err(e) => return internal(e),
    }
    let Ok(permit) = runtime.sse_permits.clone().try_acquire_owned() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "too many subscriptions");
    };
    let stream = stream::unfold(
        (
            runtime.harness().clone(),
            run,
            cursor,
            VecDeque::<AttemptEvent>::new(),
            None,
            permit,
        ),
        |(owner, run, mut after, mut buffered, mut seen_draft, permit)| async move {
            loop {
                if let Some(row) = buffered.pop_front() {
                    after = row.cursor;
                    let event = Event::default()
                        .event("harness_event")
                        .id(after.to_string())
                        .data(public_event(row).to_string());
                    return Some((
                        Ok::<_, Infallible>(event),
                        (owner, run, after, buffered, seen_draft, permit),
                    ));
                }
                match owner.ledger().events(&run, after, 64) {
                    Ok(rows) if !rows.is_empty() => buffered.extend(rows),
                    Ok(_) => {
                        if let Ok(Some(snap)) = owner.ledger().snapshot(&run) {
                            if let Some(draft) = owner.current_draft(&snap) {
                                let stamp = (draft.key.clone(), draft.live_sequence);
                                if draft.base_cursor <= after && seen_draft.as_ref() != Some(&stamp)
                                {
                                    seen_draft = Some(stamp);
                                    // Only durable events carry an SSE id for Last-Event-ID.
                                    let event = Event::default()
                                        .event("harness_draft")
                                        .json_data(draft)
                                        .ok()?;
                                    return Some((
                                        Ok(event),
                                        (owner, run, after, buffered, seen_draft, permit),
                                    ));
                                }
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    Err(e) => {
                        tracing::error!(error=%e,"harness event read failed");
                        return None;
                    }
                }
            }
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}
