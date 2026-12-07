//! Authenticated daemon projection. Driver locators, raw transcripts and the
//! dispatch scope stay with the owner of the attempt.
use super::server::ApiError;
use crate::{
    harness::{ledger::*, HarnessSelection, RoutingDecision},
    runtime::{chat_requests, chat_runtime::Runtime, conversation::ConversationDisposition},
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/v1/harness/candidates", post(candidates))
        .route("/v1/harness/profiles", get(profiles).post(save_profile))
        .route("/v1/sessions/{session}/harness", get(session_view).post(prefer))
        .route("/v1/sessions/{session}/receipts/{message}", get(receipt))
        .route("/v1/harness/runs/{run}", get(run_view))
        .route("/v1/harness/runs/{run}/events", get(events))
        .route("/v1/harness/attempts/control", post(control))
        .route("/v1/harness/attempts/observe", post(observe))
        .route("/v1/harness/attempts/show", post(attempt_view))
        .route("/v1/harness/artifacts/read", post(artifact))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
            ..Default::default()
        }
    }

    pub fn executor(&self) -> Option<&str> {
        self.decision.as_ref()?.selected.as_deref()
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
        if turn.status != ConversationStatus::Running
            || turn.disposition != ConversationDisposition::Visible
            || turn.items.iter().any(|i| {
                matches!(&i.content, ConversationItemContent::AssistantMessage { text } if !text.is_empty())
            })
        {
            return None;
        }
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
            if draft.truncated || tail > 0 { "…" } else { "" },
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

fn fail(code: StatusCode, reason: &str) -> ApiError {
    ApiError(code, json!({ "error": reason }))
}

fn internal(error: anyhow::Error) -> ApiError {
    tracing::error!(error = %error, "harness projection failed");
    fail(StatusCode::INTERNAL_SERVER_ERROR, "harness storage unavailable")
}

fn map_err<T>(result: anyhow::Result<T>, status: Option<StatusCode>) -> Result<Json<T>, ApiError> {
    result.map(Json).map_err(|error| match status {
        Some(code) => fail(code, &error.to_string()),
        None => internal(error),
    })
}

fn map_opt<T>(result: anyhow::Result<Option<T>>, missing: &str) -> Result<Json<T>, ApiError> {
    match result {
        Ok(Some(value)) => Ok(Json(value)),
        Ok(None) => Err(fail(StatusCode::NOT_FOUND, missing)),
        Err(error) => Err(internal(error)),
    }
}

async fn profiles(State(runtime): State<Arc<Runtime>>) -> Result<impl IntoResponse, ApiError> {
    map_err(runtime.harness().profiles(), None)
}

async fn save_profile(
    State(runtime): State<Arc<Runtime>>,
    Json(profile): Json<crate::harness::HarnessProfile>,
) -> Result<impl IntoResponse, ApiError> {
    map_err(runtime.harness().save_profile(profile), Some(StatusCode::CONFLICT))
}

async fn candidates(
    State(runtime): State<Arc<Runtime>>,
    Json(selection): Json<HarnessSelection>,
) -> Json<crate::harness::RoutingDecision> {
    Json(runtime.harness().candidates(&selection).await)
}

async fn prefer(
    State(runtime): State<Arc<Runtime>>,
    Path(session): Path<String>,
    Json(body): Json<Preference>,
) -> Result<impl IntoResponse, ApiError> {
    map_err(
        runtime
            .harness()
            .set_preference(&session, body.profile.as_deref())
            .map(|()| json!({ "profile": body.profile })),
        Some(StatusCode::BAD_REQUEST),
    )
}

async fn receipt(
    State(runtime): State<Arc<Runtime>>,
    Path((session, message)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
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
        Ok(input.map(|r| json!({ "input": r })))
    })();
    map_opt(result, "receipt not found")
}

async fn session_view(
    State(runtime): State<Arc<Runtime>>,
    Path(session): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    map_err(current_session(&runtime, &session), None)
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

async fn run_view(
    State(runtime): State<Arc<Runtime>>,
    Path(run): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    map_opt(
        runtime
            .harness()
            .ledger()
            .snapshot(&run)
            .and_then(|s| s.map(HarnessRunView::project).transpose()),
        "harness run not found",
    )
}

async fn attempt_view(
    State(runtime): State<Arc<Runtime>>,
    Json(key): Json<AttemptKey>,
) -> Result<impl IntoResponse, ApiError> {
    let ledger = runtime.harness().ledger();
    map_opt(
        (|| -> anyhow::Result<Option<HarnessRunView>> {
            let Some(mut snapshot) = ledger.snapshot(&key.run_id)? else {
                return Ok(None);
            };
            let Some(attempt) = ledger.attempt(&key)? else {
                return Ok(None);
            };
            snapshot.current = Some(attempt);
            snapshot.blocked = None;
            Ok(Some(HarnessRunView::project(snapshot)?))
        })(),
        "attempt not found",
    )
}

async fn observe(
    State(runtime): State<Arc<Runtime>>,
    Json(key): Json<AttemptKey>,
) -> Result<impl IntoResponse, ApiError> {
    map_err(
        runtime
            .harness()
            .refresh_observation(&key)
            .await
            .map(|phase| json!({ "key": key, "phase": phase })),
        Some(StatusCode::CONFLICT),
    )
}

async fn control(
    State(runtime): State<Arc<Runtime>>,
    Json(body): Json<BoundCommand>,
) -> Result<impl IntoResponse, ApiError> {
    map_err(
        runtime.harness().control(&body.key, &body.command).await,
        Some(StatusCode::CONFLICT),
    )
}

async fn artifact(
    State(runtime): State<Arc<Runtime>>,
    Json(pin): Json<ArtifactRef>,
) -> Result<impl IntoResponse, ApiError> {
    let ledger = runtime.harness().ledger();
    let attempt = ledger
        .attempt(&pin.key)
        .map_err(internal)?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "attempt not found"))?;
    if !attempt.artifacts.contains(&pin) {
        return Err(fail(StatusCode::NOT_FOUND, "artifact revision not found"));
    }
    let reader = runtime
        .context
        .session_reader(&attempt.session_id)
        .await
        .map_err(internal)?;
    match reader.find(&pin.key.run_id).await.map_err(internal)? {
        Some(turn) if turn.disposition == ConversationDisposition::Visible => {}
        _ => return Err(fail(StatusCode::GONE, "artifact source no longer visible")),
    }
    let mut sources: Vec<mmdb::context::RecordPin> = attempt
        .scope
        .get("sources")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| internal(e.into()))?
        .unwrap_or_default();
    if let Some(fact) = attempt.report.as_ref().and_then(|r| r.get("sources")) {
        let used: Vec<mmdb::context::RecordPin> =
            serde_json::from_value(fact.clone()).map_err(|e| internal(e.into()))?;
        sources.extend(used);
    }
    sources.sort();
    sources.dedup();
    let bound = pin.clone();
    let ledger_ref = ledger.clone();
    let access = runtime
        .context
        .access(None, mmdb::native_memory::Actor::System);
    let text = runtime
        .context
        .call(access, move |store| {
            let _sources = store.validate_current_guard(&sources, None, None)?;
            Ok(ledger_ref.read_artifact(&bound))
        })
        .await
        .map_err(|_| fail(StatusCode::GONE, "artifact sources are no longer current"))?
        .map_err(internal)?;
    if !reader.current().await.map_err(internal)? {
        return Err(fail(
            StatusCode::CONFLICT,
            "conversation visibility changed; refresh the run",
        ));
    }
    Ok(Json(json!({ "reference": pin, "text": text })))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorQuery {
    after: Option<u64>,
    limit: Option<usize>,
}

fn public_event(event: AttemptEvent) -> Value {
    let p = &event.payload;
    let payload = match event.kind.as_str() {
        "dispatch_intent" => p
            .get("decision")
            .cloned()
            .and_then(|v| serde_json::from_value::<RoutingDecision>(v).ok())
            .map(|d| json!({ "decision": d })),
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
        "attempt_outcome" => Some(json!({
            "phase": p.get("phase"),
            "artifacts": p.get("artifacts"),
            "pending_actions": p.get("pending_actions")
        })),
        "action_receipt" => Some(json!({
            "id": p.get("id"),
            "outcome": p.pointer("/receipt/outcome")
                .and_then(|v| serde_json::from_value::<crate::tools::types::ToolOutcome>(v.clone()).ok())
        })),
        "action_intent" => Some(json!({ "id": p.get("id"), "digest": p.get("digest") })),
        _ => None,
    };
    json!({
        "cursor": event.cursor, "run_id": event.run_id, "key": event.key,
        "kind": event.kind, "at_ms": event.at_ms, "payload": payload
    })
}

async fn events(
    State(runtime): State<Arc<Runtime>>,
    Path(run): Path<String>,
    Query(q): Query<CursorQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let ledger = runtime.harness().ledger();
    match ledger.snapshot(&run).map_err(internal)? {
        None => return Err(fail(StatusCode::NOT_FOUND, "harness run not found")),
        Some(s) if q.after.unwrap_or(0) > s.last_cursor => {
            return Err(fail(StatusCode::CONFLICT, "cursor is ahead of run"));
        }
        Some(_) => {}
    }
    let rows = ledger
        .events(&run, q.after.unwrap_or(0), q.limit.unwrap_or(64).clamp(1, 256))
        .map_err(internal)?;
    Ok(Json(rows.into_iter().map(public_event).collect::<Vec<_>>()))
}
