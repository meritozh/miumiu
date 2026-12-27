//! Authenticated daemon projection. Driver locators, raw transcripts and the
//! dispatch scope stay with the owner of the attempt.
use super::server::ApiError;
use crate::{
    harness::{ledger::*, HarnessSelection, RoutingDecision},
    runtime::{chat_requests, chat_runtime::Runtime, graph::GraphRun},
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use super::protocol::DaemonEventPayload;
use crate::runtime::store::RuntimeStore;
use miumiu_contracts::{
    approval::{ApprovalAnswer, ApprovalList, ApprovalResolution, ApprovalSource, ApprovalView},
    harness::{ReconcileOutcome, ReconcileRequest, SessionHarness, SessionHarnessUpdate},
    permission::ApprovalDecision,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/v1/harness/candidates", post(candidates))
        .route("/v1/harness/profiles", get(profiles).post(save_profile))
        .route("/v1/sessions/{session}/harness", get(session_view).post(update_settings))
        .route("/v1/sessions/{session}/receipts/{message}", get(receipt))
        .route("/v1/sessions/{session}/receipts/{message}/withdraw", post(withdraw))
        .route("/v1/harness/runs/{run}", get(run_view))
        .route("/v1/harness/runs/{run}/events", get(events))
        .route("/v1/harness/attempts/control", post(control))
        .route("/v1/harness/attempts/reconcile", post(reconcile))
        .route("/v1/harness/attempts/observe", post(observe))
        .route("/v1/harness/attempts/retry-projection", post(retry_projection))
        .route("/v1/harness/attempts/abandon-projection", post(abandon_projection))
        .route("/v1/harness/attempts/show", post(attempt_view))
        .route("/v1/harness/artifacts/read", post(artifact))
        .route("/v1/approvals", get(approvals))
        .route("/v1/approvals/{id}", post(decide))
}

/// Names a request among everything that waits for the owner, from where it
/// waits: short enough to type, and the same wherever the request is shown.
fn approval_id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes()).update(&[0]);
    }
    hasher.finalize().to_hex()[..12].to_owned()
}

fn attempt_approval_id(key: &AttemptKey, approval: &str) -> String {
    approval_id(&["attempt", &key.run_id, &key.attempt_id, approval])
}

/// An attempt's approval as the owner sees it.
fn attempt_approval(store: &RuntimeStore, pending: PendingApproval) -> ApprovalView {
    let PendingApproval { key, session_id, work, approval } = pending;
    ApprovalView {
        id: attempt_approval_id(&key, &approval.approval_id),
        root_session_id: store.root_session(&session_id),
        session_id,
        description: approval.description,
        source: ApprovalSource::Attempt {
            key,
            approval_id: approval.approval_id,
            kind: approval.kind,
            work_id: work.map(|binding| binding.work_id),
            expires_at_ms: approval.expires_at_ms,
        },
    }
}

/// Whether `run` waits at an approval node that the daemon answers: a run
/// that a Work owns asks its Work's owner through the Work instead.
pub(super) fn graph_waits_for_owner(run: &GraphRun) -> bool {
    run.awaits_approval() && run.work_owner.is_none()
}

/// A graph run's approval node as the owner sees it.
fn graph_approval(store: &RuntimeStore, run: GraphRun) -> Option<ApprovalView> {
    if !graph_waits_for_owner(&run) {
        return None;
    }
    let suspension = run.suspension?;
    let execution = suspension.execution_id.as_deref().unwrap_or(&suspension.node_id);
    Some(ApprovalView {
        id: approval_id(&["graph", &run.run_id, execution]),
        root_session_id: store.root_session(&run.session_id),
        session_id: run.session_id,
        description: suspension
            .payload
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("Approve this step?")
            .to_owned(),
        source: ApprovalSource::Graph { run_id: run.run_id, node_id: suspension.node_id },
    })
}

/// Everything that waits for the owner: the attempts' approvals, soonest to
/// expire first, then the graph runs stopped at an approval node.
fn pending_approvals(runtime: &Runtime) -> anyhow::Result<Vec<ApprovalView>> {
    let mut attempts = runtime.harness().ledger().pending_approvals()?;
    attempts.sort_by_key(|pending| pending.approval.expires_at_ms);
    let mut approvals: Vec<_> = attempts.into_iter().map(|pending| attempt_approval(&runtime.store, pending)).collect();
    if let Ok(graph) = runtime.graph_engine() {
        let mut runs = graph.store().awaiting_approval()?;
        runs.sort_by_key(|run| run.updated_at_ts);
        approvals.extend(runs.into_iter().filter_map(|run| graph_approval(&runtime.store, run)));
    }
    Ok(approvals)
}

/// A change to what an attempt asks the owner, as a session's streams show
/// it. A graph's approval node only changes the list (`approvals_changed`).
pub(super) enum ApprovalEvent {
    Requested(ApprovalView),
    Resolved(ApprovalResolution),
}

impl ApprovalEvent {
    fn of(store: &RuntimeStore, notice: ApprovalNotice) -> Self {
        match notice {
            ApprovalNotice::Requested(pending) => Self::Requested(attempt_approval(store, pending)),
            ApprovalNotice::Resolved { key, session_id, approval_id, decision } => Self::Resolved(ApprovalResolution {
                id: attempt_approval_id(&key, &approval_id),
                root_session_id: store.root_session(&session_id),
                session_id,
                decision,
            }),
        }
    }

    /// The session whose streams carry it.
    pub(super) fn root_session_id(&self) -> &str {
        match self {
            Self::Requested(view) => &view.root_session_id,
            Self::Resolved(resolution) => &resolution.root_session_id,
        }
    }

    /// What a stream that follows `session` shows of it: the event itself in
    /// the session it is answered in, elsewhere that the list changed.
    pub(super) fn payload_for(self, session: &str) -> DaemonEventPayload {
        match self {
            event if event.root_session_id() != session => DaemonEventPayload::ApprovalsChanged,
            Self::Requested(view) => DaemonEventPayload::ApprovalRequested(view),
            Self::Resolved(resolution) => DaemonEventPayload::ApprovalResolved(resolution),
        }
    }
}

/// Follows what attempts start and stop asking the owner, from the moment it
/// subscribes: subscribe before the turn whose approvals it should carry.
pub(super) struct ApprovalFeed {
    notices: tokio::sync::broadcast::Receiver<ApprovalNotice>,
    store: Arc<RuntimeStore>,
}

impl ApprovalFeed {
    pub(super) fn subscribe(runtime: &Runtime) -> Self {
        Self { notices: runtime.harness().ledger().subscribe_approvals(), store: runtime.store.clone() }
    }

    pub(super) async fn recv(&mut self) -> Result<ApprovalEvent, tokio::sync::broadcast::error::RecvError> {
        self.notices.recv().await.map(|notice| ApprovalEvent::of(&self.store, notice))
    }
}

async fn approvals(State(runtime): State<Arc<Runtime>>) -> Result<impl IntoResponse, ApiError> {
    map_err(pending_approvals(&runtime).map(|approvals| ApprovalList { approvals }), None)
}

/// Answers the request `id` where it waits. An attempt's approval is decided
/// on its attempt at the attempt's current control revision. The id pins the
/// action the owner saw: an attempt never changes an approval's parameters
/// under its id. So when another control moves the revision on first, the
/// decision is sent again while the request still waits. A graph's approval
/// node takes only accept or decline.
async fn decide(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<String>,
    Json(ApprovalAnswer { decision }): Json<ApprovalAnswer>,
) -> Result<Json<ApprovalResolution>, ApiError> {
    for _ in 0..3 {
        let view = pending_approvals(&runtime)
            .map_err(internal)?
            .into_iter()
            .find(|waiting| waiting.id == id)
            .ok_or_else(|| fail(StatusCode::NOT_FOUND, &format!("approval {id} no longer waits")))?;
        match &view.source {
            ApprovalSource::Graph { run_id, .. } => decide_graph(&runtime, run_id, decision).await?,
            ApprovalSource::Attempt { key, approval_id, .. } => match decide_attempt(&runtime, key, approval_id, decision).await? {
                ControlStatus::Accepted => {}
                ControlStatus::ScopeChanged => continue,
                status => return Err(fail(StatusCode::CONFLICT, &format!("approval {id} was not decided: {}", json!(status).as_str().unwrap_or_default()))),
            },
        }
        let ApprovalView { id, root_session_id, session_id, .. } = view;
        return Ok(Json(ApprovalResolution { id, root_session_id, session_id, decision: Some(decision) }));
    }
    Err(fail(StatusCode::CONFLICT, &format!("approval {id} kept changing while it was decided; try again")))
}

/// Sends the owner's decision about the approval `approval_id` of attempt
/// `key`, at the attempt's control revision as it reads now.
async fn decide_attempt(
    runtime: &Runtime,
    key: &AttemptKey,
    approval_id: &str,
    decision: ApprovalDecision,
) -> Result<ControlStatus, ApiError> {
    let harness = runtime.harness();
    let attempt = harness.ledger().attempt(key).map_err(internal)?;
    let Some((control_revision, action_digest)) = attempt.as_ref().and_then(|attempt| {
        let approval = attempt.approvals.iter().find(|approval| approval.approval_id == approval_id)?;
        Some((attempt.control_revision, approval.action_digest.clone()))
    }) else {
        return Err(fail(StatusCode::NOT_FOUND, "approval no longer waits"));
    };
    let command = ControlCommand {
        command_id: uuid::Uuid::new_v4().to_string(),
        control_revision,
        action: ControlAction::Decide { approval_id: approval_id.to_owned(), action_digest, decision },
    };
    let receipt = harness.control(key, &command).await.map_err(|error| fail(StatusCode::CONFLICT, &error.to_string()))?;
    Ok(receipt.status)
}

/// Answers the approval node graph run `run_id` stopped at.
async fn decide_graph(runtime: &Runtime, run_id: &str, decision: ApprovalDecision) -> Result<(), ApiError> {
    let approved = match decision {
        ApprovalDecision::Accept => true,
        ApprovalDecision::Decline => false,
        ApprovalDecision::AcceptForSession | ApprovalDecision::Cancel => {
            return Err(fail(StatusCode::BAD_REQUEST, "a graph run's approval node takes only accept or decline"));
        }
    };
    super::server::resolve_graph_approval(runtime, run_id.to_owned(), approved, json!({})).await.map(drop)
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
    pub mode: miumiu_contracts::permission::EffectiveMode,
    pub disclose_history: bool,
    pub disclose_standing_orders: bool,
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
            result.decision = Some(a.decision);
            result.grants = Some(HarnessGrantView {
                mode: a.scope.mode,
                disclose_history: a.scope.disclose_history,
                disclose_standing_orders: a.scope.disclose_standing_orders,
                checkout_revision: a.scope.checkout_revision,
                workspace: a.scope.workspace,
            });
            result.key = Some(a.key);
            result.previous = a.previous;
            result.control_revision = a.control_revision;
            result.usage = a.report.and_then(|r| r.usage);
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
            result.decision = Some(reason);
        }
        Ok(result)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionHarnessView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<miumiu_contracts::agent_event::HarnessDraft>,
    /// The session's own settings: the profile routing prefers and the modes
    /// its turns ask for when they name none.
    pub settings: SessionHarness,
    pub latest: Option<HarnessRunView>,
    /// The session's inputs that wait to start a turn, in queue order, each
    /// with what it waits for as the daemon tells it.
    #[serde(default)]
    pub queued: Vec<QueuedInputView>,
    /// An attempt the owner reconciles in this session, as it answers the
    /// approvals of the session's child sessions here (`waiting_in`). One of
    /// the session's own holds the session: its turn stays open, so the
    /// session's queue starts no later message (`queued` waits, and
    /// `latest` stays that turn) until it is reconciled.
    #[serde(default)]
    pub awaiting_reconciliation: Option<AwaitingReconciliation>,
    /// The session's turn whose outcome is decided but not yet in the
    /// conversation, while an input waits behind it: the projection retry
    /// holds the turn open until it brings the outcome in, and the session's
    /// queue starts no later message until then.
    #[serde(default)]
    pub awaiting_projection: Option<AwaitingProjection>,
}

/// An input that waits to start a turn of its session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueuedInputView {
    pub receipt: crate::harness::inbox::InputReceipt,
    pub waits_for: WaitsFor,
}

/// What a queued input waits for before its turn starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitsFor {
    /// It heads the queue, and the session's turn before it waits for the
    /// owner to say how its attempt ended (`awaiting_reconciliation`).
    Reconciliation { key: AttemptKey },
    /// It heads the queue, and the session's turn before it waits for the
    /// projection retry to bring its outcome in (`awaiting_projection`).
    Projection(AwaitingProjection),
    /// An earlier input heads the queue and starts first.
    EarlierInput,
    /// It heads the queue, and the session's turn before it is still
    /// running.
    RunningTurn { run_id: String },
    /// It heads the queue and a turn slot is free, but none of the above
    /// holds it: another turn of the session is open, one its queue did not
    /// start (a tool call a client made directly, a graph's step). The view
    /// reads no conversation, so it does not say which; an input about to
    /// start reads so for a moment too.
    OpenTurn,
    /// It heads the queue, none of the above holds it, and every one of the
    /// turns all sessions share is taken: it starts once one is free. A turn
    /// of the session that its queue did not start, open meanwhile, ends
    /// first all the same; the view cannot tell that one apart.
    TurnSlot,
}

/// A turn of a session whose decided outcome the projection retry has yet
/// to bring into the conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitingProjection {
    pub key: AttemptKey,
    /// How many tries failed, across starts; tries an input hurried do not
    /// count.
    pub failed: u32,
    /// How many may fail before the turn ends without its outcome.
    pub allowed: u32,
    /// When the next try is due (Unix ms).
    pub next_try_at_ms: i64,
    /// When the last try in this daemon began (Unix ms).
    pub tried_at_ms: Option<i64>,
    /// The turn is being ended without its outcome.
    pub abandoning: bool,
    /// The error the last try failed with, paths and secrets redacted and
    /// bounded as the daemon's errors are.
    pub last_error: Option<String>,
}

impl AwaitingProjection {
    fn shown(held: crate::harness::HeldProjection) -> Self {
        Self {
            key: held.key,
            failed: held.failed,
            allowed: held.allowed,
            next_try_at_ms: held.next_try_at_ms,
            tried_at_ms: held.tried_at_ms,
            abandoning: held.abandoning,
            last_error: held.last_error.as_deref().map(super::server::public_error),
        }
    }
}

/// An attempt that waits in a session for the owner to say how it ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitingReconciliation {
    pub key: AttemptKey,
    /// It is a child call's (a sub-agent one of the session's turns started,
    /// run in a child session under it), not one of the session's own turns:
    /// the owner checks what the sub-agent did, and the turn that started it
    /// may wait next.
    pub child: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundCommand {
    pub key: AttemptKey,
    pub command: ControlCommand,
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

/// Changes an existing chat session's settings. An id that names none, such
/// as a mistyped one, is refused (404) as `/chat` and `/v1/events` refuse
/// it: its settings would apply to nothing while the caller reads them back
/// as saved.
async fn update_settings(
    State(runtime): State<Arc<Runtime>>,
    Path(session): Path<String>,
    Json(update): Json<SessionHarnessUpdate>,
) -> Result<impl IntoResponse, ApiError> {
    super::server::open_session(&runtime, &session).await?;
    map_err(runtime.harness().update_session_harness(&session, update), Some(StatusCode::BAD_REQUEST))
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

/// Withdraws the message `message` of `session` (the id its sender gave it,
/// which the view's `queued[].receipt.messageId` names) while it still waits
/// to start a turn: it starts none, and what its sender typed (`text`) and
/// attached (`attachments`, by path) come back, for a client to put back
/// where they were written. `idle` when it no longer waits (its turn
/// started, or it was withdrawn): a running turn is not cancelled here. 404
/// when the session has no such message.
async fn withdraw(
    State(runtime): State<Arc<Runtime>>,
    Path((session, message)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    use crate::harness::inbox::{self, Delivery};
    let state = runtime.store.shared_state();
    let sent = inbox::sent(&state, &session, &message).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, "message not found"))?;
    let (input, (typed, attachments)) = (&sent.receipt, super::server::sent_message(&sent.canonical, &sent.model));
    let withdrawn = input.delivery == Delivery::Pending && inbox::withdraw(&state, &session, &input.request_id).map_err(internal)?;
    if withdrawn {
        // The input's own wait for its turn reads its session again and ends.
        if let Some(agent) = runtime.get_session(&session).await {
            agent.wake_input_waiters();
        }
    }
    Ok(Json(json!({
        "sessionId": session,
        "messageId": message,
        "status": if withdrawn { "withdrawn" } else { "idle" },
        "text": withdrawn.then_some(typed),
        "attachments": withdrawn.then_some(attachments),
    })))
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
    let settings = runtime.harness().session_harness(session)?;
    let state = runtime.store.shared_state();
    let started = crate::harness::inbox::latest_started(&state, session)?;
    let mut draft = None;
    let latest = started
        .clone()
        .or(chat_requests::latest(&state, session)?)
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
    let reconciling = runtime.harness().ledger().awaiting_reconciliation()?;
    let awaiting_reconciliation = waiting_in(runtime, session, &reconciling);
    let waiting = crate::harness::inbox::waiting(&state, session)?;
    // A later turn of the session started only once the one before closed,
    // so only the latest started turn can hold the session. It is named
    // while an input waits behind it: the retry remembers that one waited,
    // and that input may have been withdrawn since.
    let previous = started.map(|r| r.run.run_id);
    let awaiting_projection = previous
        .as_deref()
        .filter(|_| !waiting.is_empty())
        .and_then(|run| runtime.harness().awaited_projection(run))
        .map(AwaitingProjection::shown);
    let mut queued = Vec::new();
    for input in waiting {
        let waits_for = if !input.heads {
            WaitsFor::EarlierInput
        } else if let Some(own) = reconciling.iter().find(|a| a.session_id == session) {
            WaitsFor::Reconciliation { key: own.key.clone() }
        } else if let Some(hold) = &awaiting_projection {
            WaitsFor::Projection(hold.clone())
        } else {
            turn_ahead(runtime, previous.as_deref())?
        };
        queued.push(QueuedInputView { receipt: input.receipt, waits_for });
    }
    Ok(SessionHarnessView {
        draft,
        settings,
        latest,
        queued,
        awaiting_reconciliation,
        awaiting_projection,
    })
}

/// What the input heading a session's queue waits for when nothing holds
/// the session: the turn the queue started last (`previous`), while its run
/// is running; else a turn slot, while none is free; else another open turn
/// of the session. A free slot is what tells the last two apart: the queue
/// waits for one only once the session has no open turn.
fn turn_ahead(runtime: &Runtime, previous: Option<&str>) -> anyhow::Result<WaitsFor> {
    if let Some(run) = previous {
        let record = crate::runtime::run::RunEngine::new(runtime.store.clone()).get_run(run)?;
        if record.is_some_and(|record| record.status == crate::runtime::run::RunStatus::Running) {
            return Ok(WaitsFor::RunningTurn { run_id: run.to_owned() });
        }
    }
    Ok(if runtime.session_runtime.turn_slot_free() { WaitsFor::OpenTurn } else { WaitsFor::TurnSlot })
}

/// The attempt the owner reconciles in `session`, one at a time, of those
/// that wait (`waiting`): of those that wait in it or in a child session
/// under it, a child's first, since what its parent did depends on it. A
/// child session cannot be opened, so its attempt waits where its approvals
/// are answered, holding the workspace it ran in meanwhile.
fn waiting_in(runtime: &Runtime, session: &str, waiting: &[AttemptRecord]) -> Option<AwaitingReconciliation> {
    waiting
        .iter()
        .filter(|attempt| runtime.store.root_session(&attempt.session_id) == session)
        .min_by_key(|attempt| attempt.session_id == session)
        .map(|attempt| AwaitingReconciliation { child: attempt.session_id != session, key: attempt.key.clone() })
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

/// Records the owner's account of an attempt that waits for reconciliation:
/// a `reconcile` control at the attempt's control revision as it reads now,
/// with the owner as its actor. When another control moves the revision on
/// first, it is sent again while the attempt still waits. A refusal says
/// why: the attempt no longer waits, or (for `settled`) it has no answer to
/// keep. The control commits before its outcome is projected into the turn,
/// so a projection that fails afterwards leaves the reconciliation recorded:
/// the reply says so, and the projection retry projects it later.
async fn reconcile(
    State(runtime): State<Arc<Runtime>>,
    Json(ReconcileRequest { key, outcome, evidence }): Json<ReconcileRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let harness = runtime.harness();
    let phase = match outcome {
        ReconcileOutcome::Settled => AttemptPhase::Settled,
        ReconcileOutcome::Failed => AttemptPhase::Failed,
        ReconcileOutcome::Cancelled => AttemptPhase::Cancelled,
    };
    let waiting = |attempt: Option<&AttemptRecord>| attempt.is_some_and(|a| a.phase == AttemptPhase::NeedsReconciliation);
    for _ in 0..3 {
        let attempt = harness.ledger().attempt(&key).map_err(internal)?;
        let Some(control_revision) = attempt.as_ref().filter(|a| waiting(Some(a))).map(|a| a.control_revision) else {
            return Err(fail(StatusCode::NOT_FOUND, "attempt no longer waits for reconciliation"));
        };
        let command = ControlCommand {
            command_id: uuid::Uuid::new_v4().to_string(),
            control_revision,
            action: ControlAction::Reconcile { outcome: phase, evidence: evidence.clone(), actor: "owner".into() },
        };
        let receipt = match harness.control(&key, &command).await {
            Ok(receipt) => receipt,
            Err(error) => {
                let recorded = harness.ledger().attempt(&key).map_err(internal)?.filter(|a| {
                    a.phase == phase
                        && a.report.as_ref().and_then(|r| r.reconciliation.as_ref()).is_some_and(|note| note.actor == "owner" && note.evidence == evidence)
                });
                let Some(attempt) = recorded else {
                    return Err(fail(StatusCode::CONFLICT, &error.to_string()));
                };
                tracing::warn!(attempt_id = %key.attempt_id, %error, "reconciliation recorded; its projection is retried");
                return Ok(Json(json!({ "key": key, "phase": attempt.phase })));
            }
        };
        match receipt.status {
            ControlStatus::Accepted => return Ok(Json(json!({ "key": key, "phase": receipt.phase }))),
            ControlStatus::ScopeChanged => continue,
            ControlStatus::Blocked if waiting(harness.ledger().attempt(&key).map_err(internal)?.as_ref()) => {
                return Err(fail(StatusCode::CONFLICT, "the attempt has no answer to keep, so it cannot be reconciled as settled"));
            }
            ControlStatus::Blocked | ControlStatus::StaleFence | ControlStatus::AlreadyResolved => {
                return Err(fail(StatusCode::NOT_FOUND, "attempt no longer waits for reconciliation"));
            }
        }
    }
    Err(fail(StatusCode::CONFLICT, "the attempt kept changing while it was reconciled; try again"))
}

/// What the projection retry answers for a key it does not hold.
const NOT_HELD: &str = "no reply of this attempt waits to be saved";

/// "Try now": the projection retry tries the held reply of exactly `key` at
/// once, as a message waiting behind its turn has it do (no sooner than five
/// seconds after its last try, and not counted toward the tries it allows).
/// 404 when it holds none for `key`: another session's, an older attempt's,
/// or one already saved or given up.
async fn retry_projection(
    State(runtime): State<Arc<Runtime>>,
    Json(key): Json<AttemptKey>,
) -> Result<impl IntoResponse, ApiError> {
    if !runtime.harness().hurry_held_projection(&key, tokio::time::Instant::now()) {
        return Err(fail(StatusCode::NOT_FOUND, NOT_HELD));
    }
    Ok(Json(json!({ "key": key })))
}

/// "Stop waiting": the owner gives up the held reply of exactly `key`. A
/// reply the retry is already giving up is given up for the reason it had,
/// without another try (`given_up`). Otherwise the reply is tried once more
/// first: `saved` when that brings it into the conversation, else
/// `given_up`, the turn ended failed without it, its reason naming the owner
/// and the last error (paths and secrets redacted, bounded). 404 when the
/// retry holds none for `key`; 409 when the turn had already closed with the
/// reply (its run keeps it). 500 when the run could not be given up, or the
/// turn of a saved reply could not be closed, which the retry then
/// finishes; 500 too when the attempt, its turn, or whether the reply is
/// still owed after a failed try could not be read, which leaves the hold as
/// it was, for the retry to try on its schedule.
async fn abandon_projection(
    State(runtime): State<Arc<Runtime>>,
    Json(key): Json<AttemptKey>,
) -> Result<impl IntoResponse, ApiError> {
    use crate::harness::StoppedWaiting;
    let outcome = match runtime.harness().stop_waiting(&key, super::server::public_error).await.map_err(internal)? {
        None => return Err(fail(StatusCode::NOT_FOUND, NOT_HELD)),
        Some(StoppedWaiting::AlreadyShown) => return Err(fail(StatusCode::CONFLICT, "the reply is already in the conversation")),
        Some(StoppedWaiting::Saved) => "saved",
        Some(StoppedWaiting::GivenUp) => "given_up",
    };
    Ok(Json(json!({ "key": key, "outcome": outcome })))
}

async fn artifact(
    State(runtime): State<Arc<Runtime>>,
    Json(pin): Json<ArtifactRef>,
) -> Result<impl IntoResponse, ApiError> {
    let harness = runtime.harness();
    let attempt = harness
        .ledger()
        .attempt(&pin.key)
        .map_err(internal)?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "attempt not found"))?;
    if !attempt.artifacts.contains(&pin) {
        return Err(fail(StatusCode::NOT_FOUND, "artifact revision not found"));
    }
    let bound = pin.clone();
    let (text, _) = harness
        .with_verified_attempt_sources(
            &runtime.context,
            None,
            mmdb::Actor::System,
            &attempt,
            move |ledger| ledger.read_artifact(&bound),
        )
        .await
        .map_err(|err| match err {
            crate::harness::evidence::ArtifactReadError::SourceGone(msg) => {
                fail(StatusCode::GONE, msg)
            }
            crate::harness::evidence::ArtifactReadError::VisibilityConflict(msg) => {
                fail(StatusCode::CONFLICT, msg)
            }
            crate::harness::evidence::ArtifactReadError::Internal(e) => internal(e),
        })?;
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
        // What an agent outside the daemon did and was answered: its tool
        // calls, its context size (shown, never charged), the requests it
        // answered by itself or a session grant answered, an approval handed
        // over, and a widened mode.
        "external_tool_call" => Some(json!({
            "id": p.get("id"), "kind": p.get("kind"), "title": p.get("title"),
            "status": p.get("status"), "locations": p.get("locations")
        })),
        "context_usage" => Some(json!({ "used": p.get("used"), "size": p.get("size") })),
        "external_permission" => Some(json!({ "id": p.get("id"), "description": p.get("description"), "answer": p.get("answer") })),
        "approval_handed_over" => Some(json!({ "approval_id": p.get("approval_id") })),
        "mode_widened" => Some(json!({ "reason": p.get("reason") })),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::testing::{standard_runtime, TestServer};
    use crate::runtime::graph::{GraphRunRequest, GraphRunStatus};
    use crate::runtime::run::{RunContext, RunKind};
    use miumiu_contracts::permission::{ApprovalDecision, RequestKind};
    use std::time::Duration;

    fn builtin_decision() -> RoutingDecision {
        RoutingDecision {
            policy_version: 1,
            host: "local".into(),
            advice: None,
            selected: Some("builtin".into()),
            reason: "builtin_default".into(),
            candidates: vec![],
            workspace: None,
            profile_rev: None,
        }
    }

    /// A running attempt of `session` that asks the owner about each of
    /// `asks`: an approval id and how long it waits.
    fn asking_attempt(runtime: &Runtime, session: &str, run_id: &str, asks: &[(&str, i64)]) -> AttemptKey {
        let ledger = runtime.harness().ledger();
        let mut run = RunContext::root(session, RunKind::Chat, &Default::default());
        run.run_id = run_id.into();
        let attempt = ledger.dispatch(&run, None, builtin_decision(), AttemptScope::default()).unwrap();
        let attempt = ledger.accepted(&attempt.key, None).unwrap();
        for (id, wait_ms) in asks {
            let request = ApprovalRequest {
                id,
                digest: "digest",
                kind: RequestKind::Command,
                subject: "shell:abc",
                description: "shell · printf x",
                expires_at_ms: chrono::Utc::now().timestamp_millis() + wait_ms,
            };
            ledger.request_approval(&attempt.key, &request).unwrap();
        }
        attempt.key
    }

    fn bundle_has_graph() -> bool {
        let features = <crate::composition::DefaultBundle as crate::composition::Bundle>::compiled_features();
        features.contains(&crate::features::ORCHESTRATION_WORK_GRAPH)
            || features.contains(&crate::features::EXTENSION_MCP)
    }

    /// A graph run of `session` stopped at an approval node.
    async fn graph_at_approval(runtime: &Runtime, session: &str) -> String {
        let graph = serde_json::from_value(json!({
            "graphId": "ship", "entryNodeId": "ask", "terminalNodeIds": ["ask"],
            "nodes": [{"nodeId": "ask", "kind": "approval", "prompt": "Ship it?"}]
        }))
        .unwrap();
        let engine = runtime.graph_engine().unwrap();
        let run = engine.run(GraphRunRequest::new(session, graph, json!({}))).await.unwrap();
        assert_eq!(run.status, GraphRunStatus::Suspended);
        run.run_id
    }

    /// The approval payloads a session's stream carries, up to and with the
    /// first that `last` picks.
    async fn approval_payloads(
        events: &mut crate::daemon::client::OwnedRuntimeEvents,
        last: impl Fn(&DaemonEventPayload) -> bool,
    ) -> Vec<DaemonEventPayload> {
        let mut seen = Vec::new();
        let collected = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                let payload = event.unwrap().payload;
                if !matches!(
                    payload,
                    DaemonEventPayload::ApprovalRequested(_) | DaemonEventPayload::ApprovalResolved(_) | DaemonEventPayload::ApprovalsChanged
                ) {
                    continue;
                }
                let done = last(&payload);
                seen.push(payload);
                if done {
                    return;
                }
            }
        })
        .await;
        assert!(collected.is_ok(), "the stream ended or stalled after {} approval payloads", seen.len());
        seen
    }

    fn changed(payload: &DaemonEventPayload) -> bool {
        matches!(payload, DaemonEventPayload::ApprovalsChanged)
    }

    /// An attempt's request and its answer reach the streams of the session
    /// the request is answered in (`approval_requested` with the request as
    /// `/v1/approvals` lists it, `approval_resolved` with the answer), each
    /// followed by `approvals_changed`; another session's stream gets only
    /// `approvals_changed`. Answering a graph's approval step changes the
    /// list too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approvals_reach_the_streams_of_the_session_they_are_answered_in() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        let asking = runtime.default_session().await.unwrap().session_id().to_owned();
        let created: Value = client.post_json("/chat/new", &json!({})).await.unwrap();
        let other = created["sessionId"].as_str().unwrap().to_owned();
        let mut asking_events = client.runtime_events(&asking).await.unwrap();
        let mut other_events = client.runtime_events(&other).await.unwrap();
        for events in [&mut asking_events, &mut other_events] {
            let first = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap().unwrap();
            assert!(matches!(first.payload, DaemonEventPayload::ResyncRequired));
        }

        asking_attempt(&runtime, &asking, "run-streamed", &[("call-1", 60_000)]);
        let listed = client.approvals().await.unwrap().remove(0);
        match approval_payloads(&mut asking_events, changed).await.as_slice() {
            [DaemonEventPayload::ApprovalRequested(view), DaemonEventPayload::ApprovalsChanged] => assert_eq!(view, &listed),
            other => panic!("{other:?}"),
        }
        assert!(matches!(approval_payloads(&mut other_events, changed).await.as_slice(), [DaemonEventPayload::ApprovalsChanged]));

        client.decide(&listed.id, ApprovalDecision::AcceptForSession).await.unwrap();
        match approval_payloads(&mut asking_events, changed).await.as_slice() {
            [DaemonEventPayload::ApprovalResolved(resolution), DaemonEventPayload::ApprovalsChanged] => {
                assert_eq!((resolution.id.as_str(), resolution.root_session_id.as_str()), (listed.id.as_str(), asking.as_str()));
                assert_eq!(resolution.decision, Some(ApprovalDecision::AcceptForSession));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(approval_payloads(&mut other_events, changed).await.as_slice(), [DaemonEventPayload::ApprovalsChanged]));

        if bundle_has_graph() {
            graph_at_approval(&runtime, &asking).await;
            let step = client.approvals().await.unwrap().remove(0);
            client.decide(&step.id, ApprovalDecision::Decline).await.unwrap();
            for events in [&mut asking_events, &mut other_events] {
                assert!(matches!(approval_payloads(events, changed).await.as_slice(), [DaemonEventPayload::ApprovalsChanged]));
            }
        }
        asking_events.shutdown().await;
        other_events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A chat stream carries, while its turn runs, the requests that wait for
    /// the owner in its session and their answers, and none of another
    /// session's; the client reads them as approval events. An answer given
    /// just before the turn ends still arrives ahead of its end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_chat_stream_carries_its_sessions_approvals_while_its_turn_runs() {
        use crate::agent::types::AgentEvent;
        use crate::daemon::client::{ChatResponse, ChatSubmission, DaemonClient};
        use axum::response::sse::Sse;
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let (owner, followed) = (runtime.clone(), session.clone());
        let router = Router::new().route("/chat", post(move || {
            let (runtime, session) = (owner.clone(), followed.clone());
            async move {
                let (sender, receiver) = tokio::sync::broadcast::channel(16);
                let (tx, rx) = tokio::sync::mpsc::channel(16);
                let feed = ApprovalFeed::subscribe(&runtime);
                let asked_in = session.clone();
                let turn = async move {
                    let key = asking_attempt(&runtime, &asked_in, "run-turn", &[("call-here", 60_000)]);
                    asking_attempt(&runtime, "elsewhere", "run-elsewhere", &[("call-there", 60_000)]);
                    let ledger = runtime.harness().ledger();
                    let control_revision = ledger.current(&key.run_id)?.unwrap().control_revision;
                    let action = ControlAction::Decide { approval_id: "call-here".into(), action_digest: "digest".into(), decision: ApprovalDecision::Accept };
                    ledger.control(&key, &ControlCommand { command_id: "accept".into(), control_revision, action })?;
                    sender.send(AgentEvent::Done { stop_reason: crate::llm::types::StopReason::Stop, usage: Default::default() })?;
                    Ok(())
                };
                tokio::spawn(async move {
                    crate::daemon::server::drive_chat_sse(turn, receiver, tx, "approval-test", &session, None, None, Some(feed)).await
                });
                let mut response = Sse::new(tokio_stream::wrappers::ReceiverStream::new(rx)).into_response();
                response.headers_mut().insert(crate::daemon::protocol::DAEMON_REQUEST_ID_HEADER, axum::http::HeaderValue::from_static("approval-test"));
                response
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = DaemonClient::connected_for_test(port, "test-cap-000000000000000000000000".into());
        let ChatResponse::Stream { mut events, .. } = client.submit_chat(&session, &ChatSubmission::new("hi".into(), "hi".into())).await.unwrap() else {
            panic!("expected a stream");
        };
        let mut approvals = Vec::new();
        let ended = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                match event.unwrap() {
                    AgentEvent::Done { .. } => return,
                    event @ (AgentEvent::ApprovalRequested { .. } | AgentEvent::ApprovalResolved { .. }) => approvals.push(event),
                    _ => {}
                }
            }
        })
        .await;
        serving.abort();
        assert!(ended.is_ok(), "the turn's stream ends with its turn");
        match approvals.as_slice() {
            [AgentEvent::ApprovalRequested { approval }, AgentEvent::ApprovalResolved { resolution }] => {
                assert!(matches!(&approval.source, ApprovalSource::Attempt { approval_id, .. } if approval_id == "call-here"));
                assert_eq!((approval.root_session_id.as_str(), resolution.id.as_str()), (session.as_str(), approval.id.as_str()));
                assert_eq!(resolution.decision, Some(ApprovalDecision::Accept));
            }
            other => panic!("{other:?}"),
        }
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A model on the OpenAI Responses API (at `{url}/v1`) that runs
    /// `printf ran > ran.txt` when it is offered the shell, and says it ran
    /// once it reads the command's output. Any other request gets a plain
    /// reply, so the daemon's other model calls cannot take the script's
    /// steps.
    #[cfg(feature = "feature-shell")]
    async fn shell_running_model() -> (mockito::ServerGuard, mockito::Mock) {
        let mut server = mockito::Server::new_async().await;
        let answers = server
            .mock("POST", "/v1/responses")
            .with_header("content-type", "text/event-stream")
            .with_body_from_request(|request| {
                let body = request.utf8_lossy_body().unwrap_or_default();
                let mut events = if body.contains("function_call_output") || !body.contains(r#""name":"shell""#) {
                    vec![json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "ran it"})]
                } else {
                    let command = json!({"command": "printf ran > ran.txt"}).to_string();
                    vec![
                        json!({"type": "response.output_item.added", "output_index": 0,
                            "item": {"type": "function_call", "id": "fc_1", "call_id": "call-shell", "name": "shell", "arguments": ""}}),
                        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": command}),
                    ]
                };
                events.push(json!({"type": "response.completed", "response": {"id": "resp", "status": "completed", "output": [],
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}));
                events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>().into_bytes()
            })
            .create_async()
            .await;
        (server, answers)
    }

    /// A turn of a session set to ask, sent to the daemon's own `/chat`: its
    /// stream carries the shell's request, the owner answers it by id, the
    /// stream carries the answer before the turn ends, and the command ran
    /// only once accepted.
    #[cfg(feature = "feature-shell")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_chat_turn_asks_on_its_stream_and_runs_the_command_once_accepted() {
        use crate::agent::types::AgentEvent;
        use crate::daemon::client::{ChatResponse, ChatSubmission};
        use miumiu_contracts::permission::RuntimeMode;
        let dir = tempfile::tempdir().unwrap();
        let (model, _answers) = shell_running_model().await;
        let runtime = crate::daemon::testing::standard_runtime_answered_at(&dir, &format!("{}/v1", model.url())).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        let created: Value = client.post_json("/chat/new", &json!({})).await.unwrap();
        let session = created["sessionId"].as_str().unwrap().to_owned();
        let asking = SessionHarnessUpdate { runtime_mode: Some(Some(RuntimeMode::ApprovalRequired)), ..Default::default() };
        client.update_session_harness(&session, &asking).await.unwrap();

        let ChatResponse::Stream { mut events, .. } = client.submit_chat(&session, &ChatSubmission::new("run it".into(), "run it".into())).await.unwrap() else {
            panic!("expected a stream");
        };
        let ran = dir.path().join("ran.txt");
        let (mut asked, mut answered, mut resolved) = (Vec::new(), Vec::new(), Vec::new());
        let ended = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(event) = events.recv().await {
                match event.unwrap() {
                    AgentEvent::ApprovalRequested { approval } => {
                        assert!(!ran.exists(), "the command waits for the owner");
                        answered.push(client.decide(&approval.id, ApprovalDecision::Accept).await.unwrap());
                        asked.push(approval);
                    }
                    AgentEvent::ApprovalResolved { resolution } => resolved.push(resolution),
                    AgentEvent::Done { .. } => return,
                    AgentEvent::Error { message } => panic!("the turn failed: {message}"),
                    _ => {}
                }
            }
            panic!("the stream ended before the turn");
        })
        .await;
        assert!(ended.is_ok(), "the turn ends once its request is answered");

        let [approval] = asked.as_slice() else { panic!("{asked:?}") };
        assert_eq!((approval.session_id.as_str(), approval.root_session_id.as_str()), (session.as_str(), session.as_str()));
        assert!(matches!(&approval.source, ApprovalSource::Attempt { kind: RequestKind::Command, work_id: None, .. }), "{approval:?}");
        assert!(approval.description.starts_with("shell · "), "{}", approval.description);
        assert_eq!(resolved, answered, "the stream carries the answer as the daemon replied it");
        assert_eq!((resolved[0].id.as_str(), resolved[0].decision), (approval.id.as_str(), Some(ApprovalDecision::Accept)));
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran");
        assert!(client.approvals().await.unwrap().is_empty());

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A model on the OpenAI Responses API (at `{url}/v1`) that hands "look
    /// it up" to `delegate` when it is offered the tool, says "done" once it
    /// reads a call's output, and answers "the sub-agent's answer" to any
    /// other request (the sub-agent's, which is not offered `delegate`, and
    /// the daemon's other model calls). It keeps every request's body.
    #[cfg(feature = "feature-delegate")]
    async fn delegating_model() -> (mockito::ServerGuard, mockito::Mock, Arc<std::sync::Mutex<Vec<String>>>) {
        let mut server = mockito::Server::new_async().await;
        let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = bodies.clone();
        let answers = server
            .mock("POST", "/v1/responses")
            .with_header("content-type", "text/event-stream")
            .with_body_from_request(move |request| {
                let body = request.utf8_lossy_body().unwrap_or_default().into_owned();
                let text = |delta: &str| vec![json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": delta})];
                let mut events = if body.contains("function_call_output") {
                    text("done")
                } else if offers_delegate(&body) {
                    let task = json!({"task": "look it up"}).to_string();
                    vec![
                        json!({"type": "response.output_item.added", "output_index": 0,
                            "item": {"type": "function_call", "id": "fc_1", "call_id": "call-delegate", "name": "delegate", "arguments": ""}}),
                        json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": task}),
                    ]
                } else {
                    text("the sub-agent's answer")
                };
                kept.lock().unwrap().push(body);
                events.push(json!({"type": "response.completed", "response": {"id": "resp", "status": "completed", "output": [],
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}));
                events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>().into_bytes()
            })
            .create_async()
            .await;
        (server, answers, bodies)
    }

    /// Whether a Responses request offers the model the `delegate` tool.
    #[cfg(feature = "feature-delegate")]
    fn offers_delegate(body: &str) -> bool {
        serde_json::from_str::<Value>(body).is_ok_and(|request| {
            request["tools"].as_array().is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "delegate"))
        })
    }

    /// A chat turn sent to the daemon's own `/chat` is offered the
    /// `delegate` tool the composition root registers, and its call runs a
    /// sub-agent through the session runtime the root bound: in a child
    /// session under the turn's, under the sub-agent instructions, not
    /// offered `delegate` itself; the turn gets its answer and ids.
    #[cfg(feature = "feature-delegate")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_chat_turn_delegates_to_a_sub_agent() {
        use crate::agent::types::AgentEvent;
        use crate::daemon::client::{ChatResponse, ChatSubmission};
        let dir = tempfile::tempdir().unwrap();
        let (model, _answers, bodies) = delegating_model().await;
        let runtime = crate::daemon::testing::standard_runtime_answered_at(&dir, &format!("{}/v1", model.url())).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        let created: Value = client.post_json("/chat/new", &json!({})).await.unwrap();
        let session = created["sessionId"].as_str().unwrap().to_owned();

        let asked = "find out for me";
        let ChatResponse::Stream { mut events, .. } = client.submit_chat(&session, &ChatSubmission::new(asked.into(), asked.into())).await.unwrap() else {
            panic!("expected a stream");
        };
        let mut delegated = None;
        let ended = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(event) = events.recv().await {
                match event.unwrap() {
                    AgentEvent::ToolEnd { tool_name, result, success, .. } if tool_name == "delegate" => delegated = Some((success, result)),
                    AgentEvent::Done { .. } => return,
                    AgentEvent::Error { message } => panic!("the turn failed: {message}"),
                    _ => {}
                }
            }
            panic!("the stream ended before the turn");
        })
        .await;
        assert!(ended.is_ok(), "the turn ends");

        let (success, result) = delegated.expect("the turn called delegate");
        let returned: Value = serde_json::from_str(&result).unwrap();
        assert!(success, "{returned}");
        assert_eq!((returned["status"].as_str(), returned["output"].as_str()), (Some("completed"), Some("the sub-agent's answer")));
        let child_session = returned["childSession"].as_str().unwrap();
        assert_ne!(child_session, session);
        assert_eq!(runtime.store.root_session(child_session), session, "the sub-agent ran under the turn's session");
        // The turn's records are all written once its stream ends.
        let drained = tokio::time::timeout(Duration::from_secs(15), async { while events.recv().await.is_some() {} }).await;
        assert!(drained.is_ok(), "the stream ends after the turn");
        let page: Value = client.get_json(&format!("/v1/sessions/{session}"), &[]).await.unwrap();
        let rows: Vec<&str> = page["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|turn| turn["items"].as_array().into_iter().flatten())
            .filter(|item| item["content"]["tool_name"] == "delegate")
            .filter_map(|item| item["content"]["summary"].as_str())
            .collect();
        assert_eq!(rows, ["Delegated look it up"], "the session's row names the task the turn delegated");
        let bodies = bodies.lock().unwrap();
        assert!(bodies.iter().any(|body| offers_delegate(body) && body.contains(asked)), "the chat turn is offered delegate");
        let child = bodies
            .iter()
            .find(|body| body.contains("look it up") && !body.contains("function_call"))
            .expect("the sub-agent asked the model");
        assert!(child.contains("focused sub-agent"), "the sub-agent runs under the sub-agent instructions");
        assert!(!offers_delegate(child), "a sub-agent cannot delegate");

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A Work round's request, as the list shows it, names its Work and is
    /// answered in the round's own session.
    #[test]
    fn a_rounds_request_names_its_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = RuntimeStore::open(dir.path().join("runtime")).unwrap();
        let binding = miumiu_core::WorkBinding {
            work_id: miumiu_core::WorkId::new(),
            cycle_no: 1,
            assignment_id: miumiu_core::AssignmentId::new(),
            assignment_generation: 1,
        };
        let key = AttemptKey { run_id: "run-round".into(), attempt_id: "a-1".into(), fence: 1 };
        let approval = Approval {
            approval_id: "call-1".into(),
            action_digest: "digest".into(),
            kind: RequestKind::FileChange,
            subject: "project_write:abc".into(),
            description: "project_write · value.txt".into(),
            expires_at_ms: 9,
            phase: ApprovalPhase::Pending,
            decision: None,
        };
        let pending = PendingApproval { key: key.clone(), session_id: "worker-1".into(), work: Some(binding), approval };
        let view = attempt_approval(&store, pending);
        assert_eq!((view.session_id.as_str(), view.root_session_id.as_str()), ("worker-1", "worker-1"));
        assert_eq!(view.id, attempt_approval_id(&key, "call-1"));
        assert_eq!(
            view.source,
            ApprovalSource::Attempt { key, approval_id: "call-1".into(), kind: RequestKind::FileChange, work_id: Some(binding.work_id), expires_at_ms: 9 }
        );
    }

    /// `POST /v1/sessions/{id}/harness` changes only the settings it names:
    /// modes keep the preferred profile, a preference keeps the modes, and
    /// `null` clears one. An unknown profile is refused and changes nothing.
    /// The session's harness view and its `harness_changed` events show the
    /// settings as saved. An id that names no session is refused (404), and
    /// nothing is saved under it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_update_changes_only_the_settings_it_names() {
        use miumiu_contracts::permission::{InteractionMode, RuntimeMode};
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let mut events = client.runtime_events(&session).await.unwrap();

        let modes = SessionHarnessUpdate {
            runtime_mode: Some(Some(RuntimeMode::ApprovalRequired)),
            interaction_mode: Some(Some(InteractionMode::Plan)),
            ..Default::default()
        };
        let asking = client.update_session_harness(&session, &modes).await.unwrap();
        let expected = SessionHarness { preference: None, runtime_mode: Some(RuntimeMode::ApprovalRequired), interaction_mode: Some(InteractionMode::Plan) };
        assert_eq!(asking, expected);
        let streamed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(Ok(event)) = events.recv().await {
                    if let DaemonEventPayload::HarnessChanged(view) = event.payload {
                        if view.settings == expected {
                            return;
                        }
                    }
                }
            }
        })
        .await;
        assert!(streamed.is_ok(), "the session's stream shows its new modes");

        let prefer = SessionHarnessUpdate { preference: Some(Some("builtin".into())), ..Default::default() };
        let preferring = client.update_session_harness(&session, &prefer).await.unwrap();
        assert_eq!(preferring, SessionHarness { preference: Some("builtin".into()), ..expected.clone() });
        let unknown = SessionHarnessUpdate { preference: Some(Some("nowhere".into())), runtime_mode: Some(None), ..Default::default() };
        let refused = client.update_session_harness(&session, &unknown).await.unwrap_err();
        assert!(refused.to_string().contains("400"), "{refused:#}");
        assert_eq!(client.session_harness(&session).await.unwrap().settings, preferring, "a refused update changes nothing");
        let clear = SessionHarnessUpdate { runtime_mode: Some(None), ..Default::default() };
        let cleared = client.update_session_harness(&session, &clear).await.unwrap();
        assert_eq!(cleared, SessionHarness { runtime_mode: None, ..preferring });
        assert_eq!(client.session_harness(&session).await.unwrap().settings, cleared);

        let mistyped = format!("{session}-typo");
        let unknown = client.update_session_harness(&mistyped, &modes).await.unwrap_err();
        assert!(unknown.to_string().contains("404"), "{unknown:#}");
        assert_eq!(runtime.harness().session_harness(&mistyped).unwrap(), SessionHarness::default(), "nothing is saved under an unknown id");

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// The first `harness_changed` view on a session's stream that `wanted`
    /// picks. A stream that ends, or pushes no such view within ten seconds,
    /// fails the test.
    async fn pushed_view(
        events: &mut crate::daemon::client::OwnedRuntimeEvents,
        wanted: impl Fn(&SessionHarnessView) -> bool,
    ) -> SessionHarnessView {
        let found = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                if let Ok(DaemonEventPayload::HarnessChanged(view)) = event.map(|e| e.payload) {
                    if wanted(&view) {
                        return Some(view);
                    }
                }
            }
            None
        })
        .await;
        match found {
            Ok(Some(view)) => view,
            Ok(None) => panic!("the session's stream ended"),
            Err(_) => panic!("the session's stream pushed no such harness view within ten seconds"),
        }
    }

    /// A harness view that can't be read skips that second's push and keeps
    /// the session's stream: once the view reads again, the stream pushes
    /// what changed meanwhile. An open lease of any session that does not
    /// decode is enough. The stream used to end there, and the desktop, which
    /// does not subscribe again, then got none of the session's events.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_harness_view_that_cannot_be_read_keeps_the_sessions_stream() {
        use miumiu_contracts::permission::RuntimeMode;
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let client = &server.client;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let mut events = client.runtime_events(&session).await.unwrap();
        pushed_view(&mut events, |_| true).await;

        let ledger = runtime.harness().ledger();
        ledger.plant_undecodable_lease("from-another-version", true).unwrap();
        assert!(current_session(&runtime, &session).is_err(), "the view can't be read");
        let modes = SessionHarnessUpdate { runtime_mode: Some(Some(RuntimeMode::ApprovalRequired)), ..Default::default() };
        let saved = client.update_session_harness(&session, &modes).await.unwrap();
        // Two ticks or more read nothing.
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        ledger.plant_undecodable_lease("from-another-version", false).unwrap();
        let view = pushed_view(&mut events, |view| view.settings == saved).await;
        assert_eq!(view.settings.runtime_mode, Some(RuntimeMode::ApprovalRequired));

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// `GET /v1/approvals` lists what waits for the owner: a running
    /// attempt's pending approvals that have not expired, soonest first, then
    /// the graph runs stopped at an approval node, each under an id of its own
    /// and the session it is answered in. Each is answered by its id, and the
    /// daemon decides it where it waits: an attempt's on its attempt, at the
    /// control revision it reads then, so another decision that moved the
    /// revision on is no conflict; a graph's at its run, which takes only
    /// accept or decline. The answer replies with the resolution.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waiting_approvals_are_listed_and_decided_where_they_wait() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let key = asking_attempt(&runtime, &session, "run-asking", &[("call-later", 120_000), ("call-soon", 60_000), ("call-gone", 300)]);
        let graph_run = if bundle_has_graph() {
            Some(graph_at_approval(&runtime, &session).await)
        } else {
            None
        };
        tokio::time::sleep(Duration::from_millis(400)).await;

        let listed = server.client.approvals().await.unwrap();
        let ids: Vec<_> = listed
            .iter()
            .map(|view| match &view.source {
                ApprovalSource::Attempt { approval_id, key: listed_key, .. } => {
                    assert_eq!(listed_key, &key);
                    approval_id.as_str()
                }
                ApprovalSource::Graph { run_id, node_id } => {
                    assert_eq!((run_id.as_str(), node_id.as_str(), view.description.as_str()), (graph_run.as_deref().expect("graph available"), "ask", "Ship it?"));
                    "graph"
                }
            })
            .collect();
        let mut expected = vec!["call-soon", "call-later"];
        if graph_run.is_some() {
            expected.push("graph");
        }
        assert_eq!(ids, expected, "an expired approval no longer waits");
        assert!(listed.iter().all(|view| view.root_session_id == session && view.session_id == session));
        let unique: std::collections::BTreeSet<_> = listed.iter().map(|view| view.id.as_str()).collect();
        assert_eq!(unique.len(), listed.len());
        assert!(listed.iter().all(|view| view.id.len() == 12));

        let accepted = server.client.decide(&listed[0].id, ApprovalDecision::Accept).await.unwrap();
        assert_eq!((accepted.id.as_str(), accepted.root_session_id.as_str()), (listed[0].id.as_str(), session.as_str()));
        assert_eq!(accepted.decision, Some(ApprovalDecision::Accept));
        // That decision moved the attempt's control revision on; the daemon
        // decides the other at the revision it reads now.
        server.client.decide(&listed[1].id, ApprovalDecision::Decline).await.unwrap();
        let attempt = runtime.harness().ledger().attempt(&key).unwrap().unwrap();
        let decided: Vec<_> = attempt.approvals.iter().map(|a| (a.approval_id.as_str(), a.phase, a.decision)).collect();
        assert_eq!(
            decided,
            [
                ("call-later", ApprovalPhase::Denied, Some(ApprovalDecision::Decline)),
                ("call-soon", ApprovalPhase::Approved, Some(ApprovalDecision::Accept)),
                ("call-gone", ApprovalPhase::Pending, None),
            ]
        );
        let again = server.client.decide(&listed[0].id, ApprovalDecision::Accept).await.unwrap_err();
        assert!(again.to_string().contains("no longer waits"), "{again:#}");

        if let Some(graph_run) = graph_run {
            let graph = &listed[2];
            for wider in [ApprovalDecision::AcceptForSession, ApprovalDecision::Cancel] {
                let error = server.client.decide(&graph.id, wider).await.unwrap_err();
                assert!(error.to_string().contains("only accept or decline"), "{error:#}");
            }
            server.client.decide(&graph.id, ApprovalDecision::Accept).await.unwrap();
            let resolved = runtime.graph_engine().unwrap().store().get_run(&graph_run).unwrap().unwrap().value;
            assert_eq!(resolved.status, GraphRunStatus::Completed);
        }
        assert!(server.client.approvals().await.unwrap().is_empty());

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A session's harness view names the attempt the session waits on until
    /// it is reconciled. The attempt's turn stays open, so the owner's next
    /// message waits in the session's queue: the view lists it (`queued`) as
    /// waiting for that reconciliation while `latest` stays the turn the
    /// session waits on, and the session's stream pushes that view. The
    /// reconciliation closes the turn, the message starts by itself, and the
    /// view names no attempt to reconcile and no queued message.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sessions_view_names_the_attempt_it_waits_on_while_a_message_queues() {
        use crate::harness::inbox::{self, InputKind};
        use crate::llm::types::ChatContentPart;
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let ledger = runtime.harness().ledger();
        let state = runtime.store.shared_state();
        let view = || async {
            let path = format!("/v1/sessions/{}/harness", crate::daemon::protocol::path_segment(&session).unwrap());
            server.client.get_json::<Value>(&path, &[]).await.unwrap()
        };
        let mut events = server.client.runtime_events(&session).await.unwrap();
        assert_eq!(view().await["awaiting_reconciliation"], Value::Null);

        // A turn the session's queue started, as run_queued starts one, whose
        // attempt is left in doubt.
        let parts = vec![ChatContentPart::text("change the file")];
        let held = RunContext::chat(&session, runtime.feature_snapshot());
        let admission = chat_requests::ChatRequestReceipt {
            schema_version: 1, session_id: session.clone(), message_id: "msg-held".into(), request_id: "req-held".into(),
            run: held.clone(), content_digest: chat_requests::content_digest(&parts, &parts).unwrap(),
        };
        let input = inbox::enqueue(crate::daemon::HumanMessageOrigin::for_test(), &state, InputKind::Followup, admission, parts.clone(), parts.clone(), Default::default())
            .unwrap()
            .record;
        assert!(matches!(inbox::claim_turn(state.clone(), &input, true).unwrap(), inbox::Claim::Start(_)));
        inbox::entered_run(&state, &session, "msg-held").unwrap();
        let mut run = crate::runtime::run::RunEngine::new(runtime.store.clone()).begin(held.clone()).await.unwrap();
        let record = crate::runtime::conversation::ConversationTurnRecord::new(&session, &held.run_id, RunKind::Chat, "change the file");
        runtime.context.begin_turn(held.clone(), parts, record, None).await.unwrap();
        let attempt = ledger.dispatch(&held, None, builtin_decision(), AttemptScope::default()).unwrap();
        ledger.accepted(&attempt.key, None).unwrap();
        ledger.action_started(&attempt.key, "call-write", "digest", None).unwrap();
        let waiting = ledger.finish(&attempt.key, AttemptPhase::Failed, AttemptReport::default()).unwrap();
        assert_eq!(waiting.phase, AttemptPhase::NeedsReconciliation);
        let key = waiting.key;
        // The call returns with its attempt in doubt: the run ends, its turn stays open.
        run.fail(crate::runtime::run::StopCause::Failed, "needs_reconciliation").await.unwrap();

        // The owner's next message waits behind the open turn.
        let submission = crate::daemon::client::ChatSubmission {
            message_id: "msg-next".into(),
            ..crate::daemon::client::ChatSubmission::new("and now?".into(), "and now?".into())
        };
        server.client.admit_chat(&session, &submission).await.unwrap();
        let queued = pushed_view(&mut events, |pushed| {
            pushed.queued.iter().any(|q| q.receipt.message_id == "msg-next")
                && pushed.awaiting_reconciliation.as_ref().map(|waiting| &waiting.key) == Some(&key)
        })
        .await;
        assert_eq!(queued.latest.as_ref().map(|l| l.run_id.as_str()), Some(held.run_id.as_str()), "latest stays the turn the session waits on");
        assert_eq!(queued.queued.iter().map(|q| &q.waits_for).collect::<Vec<_>>(), [&WaitsFor::Reconciliation { key: key.clone() }]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let shown = view().await;
        assert_eq!((shown["queued"][0]["receipt"]["messageId"].as_str(), shown["queued"][0]["receipt"]["delivery"]["phase"].as_str()), (Some("msg-next"), Some("pending")));
        assert_eq!(shown["queued"][0]["waits_for"], json!({ "kind": "reconciliation", "key": key }));
        assert_eq!(shown["awaiting_reconciliation"], json!({ "key": key, "child": false }), "one of the session's own");
        assert_eq!(shown["awaiting_projection"], Value::Null);

        let request: ReconcileRequest = serde_json::from_value(json!({ "key": key, "outcome": "failed", "evidence": "nothing was written" })).unwrap();
        server.client.post_json::<Value, _>("/v1/harness/attempts/reconcile", &request).await.unwrap();
        let started = pushed_view(&mut events, |pushed| pushed.awaiting_reconciliation.is_none() && pushed.queued.is_empty()).await;
        assert_ne!(started.latest.as_ref().map(|l| l.run_id.as_str()), Some(held.run_id.as_str()), "the message started its own turn");
        assert!(matches!(
            runtime.context.turn_state(&session, &held.run_id).await.unwrap(),
            Some(mmdb::context::TurnState::Closed(summary)) if summary.outcome.status == mmdb::context::TurnStatus::Failed
        ));

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A turn of `session` that its queue started for the message `message`,
    /// as `run_queued` starts one: its run begun, its turn open and an
    /// attempt of it accepted, which the test ends. Returns the run, its
    /// guard and the attempt.
    async fn queued_turn(runtime: &Runtime, session: &str, message: &str) -> (RunContext, crate::runtime::run::RunGuard, AttemptKey) {
        use crate::harness::inbox::{self, InputKind};
        use crate::llm::types::ChatContentPart;
        let state = runtime.store.shared_state();
        let parts = vec![ChatContentPart::text("change the file")];
        let held = RunContext::chat(session, runtime.feature_snapshot());
        let admission = chat_requests::ChatRequestReceipt {
            schema_version: 1, session_id: session.into(), message_id: message.into(), request_id: format!("req-{message}"),
            run: held.clone(), content_digest: chat_requests::content_digest(&parts, &parts).unwrap(),
        };
        let input = inbox::enqueue(crate::daemon::HumanMessageOrigin::for_test(), &state, InputKind::Followup, admission, parts.clone(), parts.clone(), Default::default())
            .unwrap()
            .record;
        assert!(matches!(inbox::claim_turn(state.clone(), &input, true).unwrap(), inbox::Claim::Start(_)));
        inbox::entered_run(&state, session, message).unwrap();
        let run = crate::runtime::run::RunEngine::new(runtime.store.clone()).begin(held.clone()).await.unwrap();
        let record = crate::runtime::conversation::ConversationTurnRecord::new(session, &held.run_id, RunKind::Chat, "change the file");
        runtime.context.begin_turn(held.clone(), parts, record, None).await.unwrap();
        let ledger = runtime.harness().ledger();
        let attempt = ledger.dispatch(&held, None, builtin_decision(), AttemptScope::default()).unwrap();
        ledger.accepted(&attempt.key, None).unwrap();
        (held, run, attempt.key)
    }

    /// `run`'s turn in `session` as the conversation has it. The read is
    /// tried again while a later turn of the session keeps changing its
    /// conversation ("changed repeatedly", "changed while indexing").
    async fn turn_of(runtime: &Runtime, session: &str, run: &str) -> crate::runtime::conversation::ConversationTurnRecord {
        let mut read = runtime.context.runtime.get_conversation_turn(session, run).await;
        for _ in 0..50 {
            if read.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            read = runtime.context.runtime.get_conversation_turn(session, run).await;
        }
        read.unwrap().expect("the turn is in the conversation")
    }

    /// The assistant messages of `run`'s turn in `session` (`turn_of`).
    async fn answers_of(runtime: &Runtime, session: &str, run: &str) -> Vec<String> {
        use crate::runtime::conversation::ConversationItemContent;
        turn_of(runtime, session, run)
            .await
            .items
            .into_iter()
            .filter_map(|item| match item.content {
                ConversationItemContent::AssistantMessage { text } => Some(text),
                _ => None,
            })
            .collect()
    }

    /// A turn whose answer is decided but not yet in the conversation holds
    /// its session until the projection retry saves the answer, whose first
    /// try comes 30 s after it took the turn. A message waiting behind the
    /// turn has the retry try at once, whether the retry held the turn
    /// before the message came (the session's queue hurries it) or took it
    /// while the message waited (it tries at once): within seconds the turn
    /// closes completed with the answer, and the message starts its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_waiting_behind_an_unsaved_answer_hurries_its_retry() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        for held_first in [true, false] {
            let created: Value = server.client.post_json("/chat/new", &json!({})).await.unwrap();
            let session = created["sessionId"].as_str().unwrap().to_owned();
            let mut events = server.client.runtime_events(&session).await.unwrap();
            let (held, run, key) = queued_turn(&runtime, &session, "msg-held").await;
            let answered = AttemptReport { projection: Some(OutcomeProjection::Answer), answer: Some("the late answer".into()), ..Default::default() };
            runtime.harness().ledger().finish(&key, AttemptPhase::Settled, answered).unwrap();
            // The call returns without bringing the answer into its turn: the run and the turn stay open.
            drop(run);
            if held_first {
                runtime.harness().retry_projection(&key);
            }
            let submission = crate::daemon::client::ChatSubmission {
                message_id: "msg-next".into(),
                ..crate::daemon::client::ChatSubmission::new("and now?".into(), "and now?".into())
            };
            server.client.admit_chat(&session, &submission).await.unwrap();
            if !held_first {
                pushed_view(&mut events, |pushed| pushed.queued.iter().any(|q| q.receipt.message_id == "msg-next")).await;
                // The message waits behind the open turn before the retry takes it.
                tokio::time::sleep(Duration::from_millis(500)).await;
                runtime.harness().retry_projection(&key);
            }
            let started = pushed_view(&mut events, |pushed| {
                pushed.queued.is_empty() && pushed.latest.as_ref().is_some_and(|l| l.run_id != held.run_id)
            })
            .await;
            assert!(started.latest.is_some(), "held first: {held_first}");
            assert!(
                matches!(
                    runtime.context.turn_state(&session, &held.run_id).await.unwrap(),
                    Some(mmdb::context::TurnState::Closed(summary)) if summary.outcome.status == mmdb::context::TurnStatus::Completed
                ),
                "held first: {held_first}"
            );
            assert_eq!(answers_of(&runtime, &session, &held.run_id).await, ["the late answer"], "held first: {held_first}");
            assert!(runtime.harness().ledger().pending_projections().unwrap().iter().all(|a| a.key != key));
            events.shutdown().await;
        }

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A turn whose decided answer the projection retry cannot yet bring
    /// into the conversation holds its session, and the session's view says
    /// so. A message queued behind the turn waits for it while it runs, then,
    /// once the retry holds it, for the answer's projection
    /// (`awaiting_projection`): the tries that failed as the ledger counted
    /// them (the try the waiting message hurried does not count), the tries
    /// allowed, when the last began and the next is due, and the last error
    /// with its paths redacted. A message after it waits for the earlier one.
    /// The hold changing alone pushes the view. Once both are withdrawn the
    /// view names no hold, though the retry still holds the answer; a
    /// message queued again waits for it. Once the answer is saved the turn
    /// closes completed, the message starts, and the view names no hold.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sessions_view_names_the_unsaved_answer_a_message_waits_behind() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let ledger = runtime.harness().ledger();
        let view = || async {
            let path = format!("/v1/sessions/{}/harness", crate::daemon::protocol::path_segment(&session).unwrap());
            server.client.get_json::<Value>(&path, &[]).await.unwrap()
        };
        let mut events = server.client.runtime_events(&session).await.unwrap();
        let (held, run, key) = queued_turn(&runtime, &session, "msg-held").await;
        let answered = AttemptReport { projection: Some(OutcomeProjection::Answer), answer: Some("the late answer".into()), ..Default::default() };
        ledger.finish(&key, AttemptPhase::Settled, answered).unwrap();
        // The call has not returned yet: its run and its turn are open.
        drop(run);
        for message in ["msg-next", "msg-after"] {
            let submission = crate::daemon::client::ChatSubmission {
                message_id: message.into(),
                ..crate::daemon::client::ChatSubmission::new("and now?".into(), "and now?".into())
            };
            server.client.admit_chat(&session, &submission).await.unwrap();
        }
        let waiting = pushed_view(&mut events, |pushed| pushed.queued.len() == 2).await;
        let waits: Vec<_> = waiting.queued.iter().map(|q| (q.receipt.message_id.as_str(), &q.waits_for)).collect();
        assert_eq!(waits, [("msg-next", &WaitsFor::RunningTurn { run_id: held.run_id.clone() }), ("msg-after", &WaitsFor::EarlierInput)]);
        assert!(waiting.awaiting_projection.is_none());

        // Two starts could not bring the answer in, and the run's record no
        // longer reads: the error names a path. The call hands the answer to
        // the retry, which tries it at once for the waiting message.
        for _ in 0..2 {
            ledger.projection_failed(&key).unwrap();
        }
        let state = runtime.store.shared_state();
        let record = state.get("runtime.runs", &held.run_id).unwrap().unwrap().value;
        let private = dir.path().join("private-notes");
        let mut unreadable = record.clone();
        unreadable["startedAtTs"] = json!(private.to_str().unwrap());
        state.put("runtime.runs", &held.run_id, unreadable).unwrap();
        runtime.harness().retry_projection(&key);
        let holding = pushed_view(&mut events, |pushed| pushed.awaiting_projection.as_ref().is_some_and(|hold| hold.last_error.is_some())).await;
        let hold = holding.awaiting_projection.clone().unwrap();
        assert_eq!((&hold.key, hold.failed, hold.allowed, hold.abandoning), (&key, 2, 12, false), "the hurried try did not count");
        let error = hold.last_error.as_deref().unwrap();
        assert!(error.contains("<path>") && !error.contains(private.to_str().unwrap()), "{error}");
        assert!(hold.tried_at_ms.is_some_and(|tried| tried <= hold.next_try_at_ms));
        let waits: Vec<_> = holding.queued.iter().map(|q| &q.waits_for).collect();
        assert_eq!(waits, [&WaitsFor::Projection(hold.clone()), &WaitsFor::EarlierInput]);
        assert_eq!(ledger.projection_failures(&key).unwrap(), Some(2));
        let shown = view().await;
        assert_eq!((shown["queued"][0]["waits_for"]["kind"].as_str(), shown["queued"][1]["waits_for"]["kind"].as_str()), (Some("projection"), Some("earlier_input")));
        assert_eq!((&shown["awaiting_projection"]["key"], &shown["awaiting_projection"]["failed"]), (&json!(key), &json!(2)));

        // Their sender withdraws both (Ctrl-C in `miumiu chat`): nothing
        // waits behind the turn any more.
        let agent = runtime.get_session(&session).await.unwrap();
        for queued in &holding.queued {
            assert_eq!(agent.cancel_input_request(&queued.receipt.request_id).unwrap(), "withdrawn");
        }
        let withdrawn = pushed_view(&mut events, |pushed| pushed.queued.is_empty()).await;
        assert_eq!(withdrawn.awaiting_projection, None, "the view names no hold once nothing waits behind it");
        assert!(runtime.harness().awaited_projection(&held.run_id).is_some(), "the retry still holds the answer");
        let submission = crate::daemon::client::ChatSubmission {
            message_id: "msg-again".into(),
            ..crate::daemon::client::ChatSubmission::new("and now?".into(), "and now?".into())
        };
        server.client.admit_chat(&session, &submission).await.unwrap();
        let again = pushed_view(&mut events, |pushed| !pushed.queued.is_empty()).await;
        let hold = again.awaiting_projection.clone().expect("a message waits behind the held turn again");
        let waits: Vec<_> = again.queued.iter().map(|q| (q.receipt.message_id.as_str(), &q.waits_for)).collect();
        assert_eq!(waits, [("msg-again", &WaitsFor::Projection(hold))]);

        // The record reads again; the next hurried try saves the answer.
        state.put("runtime.runs", &held.run_id, record).unwrap();
        assert!(runtime.harness().hurry_projection(&held.run_id, tokio::time::Instant::now()));
        let started = pushed_view(&mut events, |pushed| pushed.awaiting_projection.is_none() && pushed.queued.iter().all(|q| q.receipt.message_id != "msg-again")).await;
        assert_ne!(started.latest.as_ref().map(|l| l.run_id.as_str()), Some(held.run_id.as_str()), "the message started its own turn");
        assert!(matches!(
            runtime.context.turn_state(&session, &held.run_id).await.unwrap(),
            Some(mmdb::context::TurnState::Closed(summary)) if summary.outcome.status == mmdb::context::TurnStatus::Completed
        ));
        assert_eq!(answers_of(&runtime, &session, &held.run_id).await, ["the late answer"]);

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// The owner reaches a turn whose answer the projection retry holds by
    /// the attempt's key alone. "Try now" (`retry-projection`) and "Stop
    /// waiting" (`abandon-projection`) refuse a key the retry does not hold
    /// (404): an older attempt's of the run, another run's. Here the answer
    /// can never be saved (its text is lost): trying it now is accepted and
    /// fails again; stopping gives it up, so the held turn closes failed, its
    /// error naming the owner and the last error, the message waiting behind
    /// it starts, and the view names no hold. Stopping again is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_owner_tries_now_or_stops_waiting_for_an_unsaved_answer_by_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let ledger = runtime.harness().ledger();
        let mut events = server.client.runtime_events(&session).await.unwrap();
        let (held, run, key) = queued_turn(&runtime, &session, "msg-held").await;
        let pin = ledger.artifact(&key, "answer", "the late answer").unwrap();
        let answered = AttemptReport { projection: Some(OutcomeProjection::Answer), artifact: Some(pin.clone()), ..Default::default() };
        ledger.finish(&key, AttemptPhase::Settled, answered).unwrap();
        drop(run);
        ledger.plant_lost_artifact(&pin).unwrap();
        runtime.harness().retry_projection(&key);
        let submission = crate::daemon::client::ChatSubmission {
            message_id: "msg-next".into(),
            ..crate::daemon::client::ChatSubmission::new("and now?".into(), "and now?".into())
        };
        server.client.admit_chat(&session, &submission).await.unwrap();
        pushed_view(&mut events, |pushed| pushed.awaiting_projection.as_ref().is_some_and(|hold| hold.last_error.is_some())).await;

        let post = |path: &'static str, key: AttemptKey| {
            let client = &server.client;
            async move { client.post_json::<Value, _>(path, &key).await }
        };
        let older = AttemptKey { fence: key.fence + 1, ..key.clone() };
        let elsewhere = AttemptKey { run_id: "run-elsewhere".into(), ..key.clone() };
        for path in ["/v1/harness/attempts/retry-projection", "/v1/harness/attempts/abandon-projection"] {
            for wrong in [&older, &elsewhere] {
                let refused = post(path, wrong.clone()).await.unwrap_err().to_string();
                assert!(refused.contains("HTTP 404") && refused.contains("no reply of this attempt waits to be saved"), "{path}: {refused}");
            }
        }
        assert_eq!(post("/v1/harness/attempts/retry-projection", key.clone()).await.unwrap()["key"], json!(key));
        assert!(runtime.harness().awaited_projection(&held.run_id).is_some(), "the try failed again; the answer is still held");

        let stopped = post("/v1/harness/attempts/abandon-projection", key.clone()).await.unwrap();
        assert_eq!(stopped, json!({ "key": key, "outcome": "given_up" }));
        let started = pushed_view(&mut events, |pushed| {
            pushed.awaiting_projection.is_none() && pushed.queued.iter().all(|q| q.receipt.message_id != "msg-next")
        })
        .await;
        assert_ne!(started.latest.as_ref().map(|l| l.run_id.as_str()), Some(held.run_id.as_str()), "the message started its own turn");
        assert!(matches!(
            runtime.context.turn_state(&session, &held.run_id).await.unwrap(),
            Some(mmdb::context::TurnState::Closed(summary)) if summary.outcome.status == mmdb::context::TurnStatus::Failed
        ));
        let turn = turn_of(&runtime, &session, &held.run_id).await;
        assert_eq!(
            turn.error.as_deref(),
            Some("the answer could not be shown: the owner stopped waiting for it (last error: artifact content unavailable)")
        );
        let again = post("/v1/harness/attempts/abandon-projection", key.clone()).await.unwrap_err().to_string();
        assert!(again.contains("HTTP 404"), "{again}");

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// "Stop waiting" for a turn that already closed with its outcome (the
    /// live call completed the run and closed the turn, then the
    /// acknowledgement failed) is refused with 409: the reply is already in
    /// the conversation. The run stays completed, and what was left of the
    /// projection is finished, so nothing is held any more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_the_wait_for_a_turn_that_closed_is_refused_with_409() {
        use crate::runtime::conversation::ConversationStatus;
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let ledger = runtime.harness().ledger();
        let (held, mut run, key) = queued_turn(&runtime, &session, "msg-held").await;
        ledger.finish(&key, AttemptPhase::Settled, AttemptReport::default()).unwrap();
        run.complete().await.unwrap();
        let outcome = crate::runtime::context::turn_outcome(ConversationStatus::Completed, None, None, None).unwrap();
        runtime.context.close_turn(&held, outcome, None).await.unwrap();
        runtime.harness().retry_projection(&key);

        let refused = server.client.post_json::<Value, _>("/v1/harness/attempts/abandon-projection", &key).await.unwrap_err().to_string();
        assert!(refused.contains("HTTP 409") && refused.contains("the reply is already in the conversation"), "{refused}");
        let record = crate::runtime::run::RunEngine::new(runtime.store.clone()).get_run(&held.run_id).unwrap().unwrap();
        assert_eq!((record.status, record.error), (crate::runtime::run::RunStatus::Completed, None));
        assert!(ledger.pending_projections().unwrap().iter().all(|a| a.key != key));
        let again = server.client.post_json::<Value, _>("/v1/harness/attempts/abandon-projection", &key).await.unwrap_err().to_string();
        assert!(again.contains("HTTP 404"), "{again}");

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// The owner withdraws a message that waits behind a held turn by the id
    /// it was sent with (the one `miumiu harness submit` prints, and the
    /// view's `queued[].receipt.messageId`): its receipt reads withdrawn, the
    /// view lists it no more, and the text it carried comes back. Once it no
    /// longer waits the same request is `idle`, with no text; a message the
    /// session never got is not found.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_message_is_withdrawn_by_the_id_it_was_sent_with() {
        use crate::harness::inbox::{self, Delivery};
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let ledger = runtime.harness().ledger();
        let mut events = server.client.runtime_events(&session).await.unwrap();
        let (_held, mut run, key) = queued_turn(&runtime, &session, "msg-held").await;
        ledger.action_started(&key, "call-write", "digest", None).unwrap();
        assert_eq!(ledger.finish(&key, AttemptPhase::Failed, AttemptReport::default()).unwrap().phase, AttemptPhase::NeedsReconciliation);
        run.fail(crate::runtime::run::StopCause::Failed, "needs_reconciliation").await.unwrap();
        let submission = crate::daemon::client::ChatSubmission {
            message_id: "msg-next".into(),
            ..crate::daemon::client::ChatSubmission::new("and now?".into(), "and now?".into())
        };
        server.client.admit_chat(&session, &submission).await.unwrap();
        pushed_view(&mut events, |pushed| pushed.queued.iter().any(|q| q.receipt.message_id == "msg-next")).await;

        let withdraw = |message: &str| {
            let path = format!(
                "/v1/sessions/{}/receipts/{}/withdraw",
                crate::daemon::protocol::path_segment(&session).unwrap(),
                crate::daemon::protocol::path_segment(message).unwrap()
            );
            let client = &server.client;
            async move { client.post_json::<Value, _>(&path, &json!({})).await }
        };
        let withdrawn = withdraw(&submission.message_id).await.unwrap();
        assert_eq!(
            (withdrawn["status"].as_str(), withdrawn["text"].as_str(), &withdrawn["attachments"]),
            (Some("withdrawn"), Some("and now?"), &json!([]))
        );
        let state = runtime.store.shared_state();
        assert_eq!(inbox::receipt(&state, &session, "msg-next").unwrap().unwrap().delivery, Delivery::Withdrawn);
        pushed_view(&mut events, |pushed| pushed.queued.is_empty()).await;
        let again = withdraw(&submission.message_id).await.unwrap();
        assert_eq!((again["status"].as_str(), &again["text"], &again["attachments"]), (Some("idle"), &Value::Null, &Value::Null));
        let missing = withdraw("msg-never-sent").await.unwrap_err().to_string();
        assert!(missing.contains("HTTP 404"), "{missing}");

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A withdrawn message gives back what its sender typed, with no line for
    /// an image or a file it carried and no text at all for a message that
    /// was only a file, and its attachments, in the order they were sent, by
    /// the path the daemon resolved and the name they were sent with (both
    /// may hold parentheses).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_withdrawn_message_gives_back_what_was_typed_and_attached() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let ledger = runtime.harness().ledger();
        let mut events = server.client.runtime_events(&session).await.unwrap();
        let (_held, mut run, key) = queued_turn(&runtime, &session, "msg-held").await;
        ledger.action_started(&key, "call-write", "digest", None).unwrap();
        assert_eq!(ledger.finish(&key, AttemptPhase::Failed, AttemptReport::default()).unwrap().phase, AttemptPhase::NeedsReconciliation);
        run.fail(crate::runtime::run::StopCause::Failed, "needs_reconciliation").await.unwrap();

        let files = tempfile::tempdir().unwrap();
        let folder = files.path().join("old (2)");
        std::fs::create_dir(&folder).unwrap();
        // A file as the desktop attaches it, and as the withdrawal gives it back.
        let attachment = |name: &str, bytes: &[u8], mime_type: &str, is_image: bool| {
            let path = folder.join(name);
            std::fs::write(&path, bytes).unwrap();
            let sent = crate::runtime::conversation::AttachmentRef {
                path: path.to_string_lossy().into_owned(),
                name: name.to_owned(),
                mime_type: None,
                size_bytes: None,
                is_image: false,
            };
            let resolved = std::fs::canonicalize(&path).unwrap();
            let back = json!({ "path": resolved.to_string_lossy(), "name": name, "mimeType": mime_type, "isImage": is_image });
            (sent, back)
        };
        let (screenshot, report) = (
            attachment("screenshot.png", b"\x89PNG\r\n\x1a\n", "image/png", true),
            attachment("q3 (final).pdf", b"%PDF-1.4\n", "application/pdf", false),
        );
        let sent = [
            ("msg-image", "what is this?", vec![screenshot.clone()]),
            ("msg-file", "", vec![report.clone()]),
            ("msg-text-file", "sum it up", vec![report.clone()]),
            ("msg-text-file-image", "compare these", vec![report, screenshot]),
        ];
        for (message_id, text, attached) in &sent {
            let submission = crate::daemon::client::ChatSubmission {
                message_id: (*message_id).into(),
                attachments: attached.iter().map(|(sent, _)| sent.clone()).collect(),
                ..crate::daemon::client::ChatSubmission::new((*text).into(), (*text).into())
            };
            server.client.admit_chat(&session, &submission).await.unwrap();
        }
        pushed_view(&mut events, |pushed| pushed.queued.len() == sent.len()).await;

        for (message_id, text, attached) in &sent {
            let path = format!(
                "/v1/sessions/{}/receipts/{message_id}/withdraw",
                crate::daemon::protocol::path_segment(&session).unwrap()
            );
            let withdrawn = server.client.post_json::<Value, _>(&path, &json!({})).await.unwrap();
            let back: Vec<&Value> = attached.iter().map(|(_, back)| back).collect();
            assert_eq!(
                (withdrawn["status"].as_str(), withdrawn["text"].as_str(), &withdrawn["attachments"]),
                (Some("withdrawn"), Some(*text), &json!(back)),
                "{message_id}"
            );
        }
        pushed_view(&mut events, |pushed| pushed.queued.is_empty()).await;

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A message heading the queue of a session that holds nothing waits,
    /// while every turn all sessions share is taken, for one to be free
    /// (`turn_slot`), and starts once one is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sessions_view_names_the_turn_slot_a_message_waits_for() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let slots = runtime.session_runtime.turn_slots.clone();
        let all = u32::try_from(slots.available_permits()).unwrap();
        let taken = slots.acquire_many_owned(all).await.unwrap();
        let mut events = server.client.runtime_events(&session).await.unwrap();
        let submission = crate::daemon::client::ChatSubmission {
            message_id: "msg-next".into(),
            ..crate::daemon::client::ChatSubmission::new("and now?".into(), "and now?".into())
        };
        let admitted = server.client.admit_chat(&session, &submission).await.unwrap();
        let run = admitted["request"]["run"]["runId"].as_str().unwrap().to_owned();
        let waiting = pushed_view(&mut events, |pushed| !pushed.queued.is_empty()).await;
        let waits: Vec<_> = waiting.queued.iter().map(|q| (q.receipt.message_id.as_str(), &q.waits_for)).collect();
        assert_eq!(waits, [("msg-next", &WaitsFor::TurnSlot)]);

        drop(taken);
        let runs = crate::runtime::run::RunEngine::new(runtime.store.clone());
        let started = tokio::time::timeout(Duration::from_secs(10), async {
            while runs.get_run(&run).unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert!(started.await.is_ok(), "the message starts once a turn slot is free");

        events.shutdown().await;
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// A child call's attempt left in doubt (a delegate call whose child lost
    /// its process, say) waits in its root session's view, where its
    /// approvals are answered, ahead of the root session's own attempt: what
    /// the parent did depends on it. The view says it is a child call's, so
    /// the owner knows the check is of the sub-agent, not of the turn. Until the owner reconciles it there it
    /// holds the workspace it wrote in; then its run and turn end, the
    /// workspace is free, and the view names the parent's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_attempt_in_doubt_waits_in_its_root_sessions_view() {
        use crate::runtime::run::{RunEngine, RunStatus};
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let ledger = runtime.harness().ledger();
        let shown = || async {
            let path = format!("/v1/sessions/{}/harness", crate::daemon::protocol::path_segment(&session).unwrap());
            let view = server.client.get_json::<Value>(&path, &[]).await.unwrap();
            serde_json::from_value::<Option<AwaitingReconciliation>>(view["awaiting_reconciliation"].clone()).unwrap()
        };
        let reconcile = |key: &AttemptKey| {
            let request: ReconcileRequest =
                serde_json::from_value(json!({ "key": key, "outcome": "failed", "evidence": "nothing was written" })).unwrap();
            let client = &server.client;
            async move { client.post_json::<Value, _>("/v1/harness/attempts/reconcile", &request).await.unwrap() }
        };
        let workspace = dir.path().join("shared");
        std::fs::create_dir_all(&workspace).unwrap();
        let writing_in = |workspace: Option<&std::path::Path>| AttemptScope { workspace: workspace.map(Into::into), ..AttemptScope::default() };
        let in_doubt = |run: &RunContext, workspace: Option<&std::path::Path>| {
            let attempt = ledger.dispatch(run, None, builtin_decision(), writing_in(workspace)).unwrap();
            ledger.accepted(&attempt.key, None).unwrap();
            ledger.action_started(&attempt.key, "call-write", "digest", None).unwrap();
            ledger.finish(&attempt.key, AttemptPhase::Failed, AttemptReport::default()).unwrap().key
        };

        // The parent's attempt waits on its delegate call; the child wrote in the workspace.
        let mut parent = RunContext::root(&session, RunKind::Chat, &Default::default());
        parent.run_id = "run-parent".into();
        let parent_key = in_doubt(&parent, None);
        let features = Default::default();
        let child = runtime.store.child_session(&session, &parent.run_id, "call-1").unwrap();
        let child_run = parent.in_child_session(&child.session, &child.run, &features);
        let runs = RunEngine::new(runtime.store.clone());
        // Left running for reconciliation, as a child call in doubt leaves it.
        std::mem::forget(runs.begin_child(child_run.clone()).await.unwrap().expect("the child's run begins"));
        let opened = crate::runtime::conversation::ConversationTurnRecord::new(&child.session, &child.run, RunKind::Subagent, "look it up");
        let task = vec![crate::llm::types::ChatContentPart::text("look it up")];
        runtime.context.begin_child_turn(child_run.clone(), task, opened, Vec::new()).await.unwrap();
        let child_key = in_doubt(&child_run, Some(&workspace));
        assert_eq!(shown().await, Some(AwaitingReconciliation { key: child_key.clone(), child: true }), "the child's first");

        let mut elsewhere = RunContext::root("elsewhere", RunKind::Chat, &Default::default());
        elsewhere.run_id = "run-elsewhere".into();
        let busy = ledger.dispatch(&elsewhere, None, builtin_decision(), writing_in(Some(&workspace))).unwrap_err();
        let conflict = busy.downcast_ref::<LeaseConflict>().unwrap();
        assert_eq!((conflict.reason, &conflict.owner), ("workspace_busy", &child_key));

        assert_eq!(reconcile(&child_key).await["phase"], "failed");
        assert_eq!(runs.get_run(&child.run).unwrap().unwrap().status, RunStatus::Failed);
        let turn = runtime.context.turn_state(&child.session, &child.run).await.unwrap();
        assert!(matches!(turn, Some(mmdb::context::TurnState::Closed(_))), "the child's turn ended: {turn:?}");
        ledger.dispatch(&elsewhere, None, builtin_decision(), writing_in(Some(&workspace))).unwrap();
        assert_eq!(shown().await, Some(AwaitingReconciliation { key: parent_key.clone(), child: false }), "then the parent's");
        reconcile(&parent_key).await;
        assert_eq!(shown().await, None);

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    /// The owner reconciles an attempt that waits for it by its key alone:
    /// the daemon records the outcome as the owner's at the attempt's control
    /// revision as it reads now. `settled` without an answer to keep is
    /// refused while the attempt keeps waiting; once it is reconciled it no
    /// longer waits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_owner_reconciles_a_waiting_attempt_by_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let server = TestServer::start(runtime.clone()).await;
        let session = runtime.default_session().await.unwrap().session_id().to_owned();
        let ledger = runtime.harness().ledger();
        // A chat turn whose run record the outcome is projected into.
        let run = RunContext::chat(&session, runtime.feature_snapshot());
        let record = crate::runtime::conversation::ConversationTurnRecord::new(&session, &run.run_id, RunKind::Chat, "write it");
        let parts = vec![crate::llm::types::ChatContentPart::text("write it")];
        let _turn = runtime.context.begin_turn(run.clone(), parts, record, None).await.unwrap();
        let _run = crate::runtime::run::RunEngine::new(runtime.store.clone()).begin(run.clone()).await.unwrap();
        let attempt = ledger.dispatch(&run, None, builtin_decision(), AttemptScope::default()).unwrap();
        let attempt = ledger.accepted(&attempt.key, None).unwrap();
        // A write in flight leaves its outcome in doubt.
        ledger.action_started(&attempt.key, "call-write", "digest", None).unwrap();
        let waiting = ledger.finish(&attempt.key, AttemptPhase::Failed, AttemptReport::default()).unwrap();
        assert_eq!(waiting.phase, AttemptPhase::NeedsReconciliation);
        let key = waiting.key.clone();
        let reconcile = |outcome: &str, evidence: &str| {
            let request: ReconcileRequest =
                serde_json::from_value(json!({ "key": key, "outcome": outcome, "evidence": evidence })).unwrap();
            let client = &server.client;
            async move { client.post_json::<Value, _>("/v1/harness/attempts/reconcile", &request).await }
        };

        let settled = reconcile("settled", "it wrote the file").await.unwrap_err();
        assert!(settled.to_string().contains("no answer to keep"), "{settled:#}");
        let empty = reconcile("failed", "  ").await.unwrap_err();
        assert!(empty.to_string().contains("evidence"), "{empty:#}");
        assert_eq!(ledger.attempt(&key).unwrap().unwrap().phase, AttemptPhase::NeedsReconciliation);

        let reply = reconcile("failed", "the file is unchanged").await.unwrap();
        assert_eq!(reply["phase"], "failed");
        let reconciled = ledger.attempt(&key).unwrap().unwrap();
        assert_eq!(reconciled.phase, AttemptPhase::Failed);
        let note = reconciled.report.unwrap().reconciliation.unwrap();
        assert_eq!(
            (note.actor.as_str(), note.evidence.as_str(), note.resolved_actions.as_slice()),
            ("owner", "the file is unchanged", ["call-write".to_owned()].as_slice())
        );

        let again = reconcile("cancelled", "twice").await.unwrap_err();
        assert!(again.to_string().contains("no longer waits"), "{again:#}");

        // An attempt whose run has no record to project the outcome into: the
        // reconciliation is recorded all the same, and the reply says so.
        let mut orphan = RunContext::root(&session, RunKind::Chat, &Default::default());
        orphan.run_id = "run-unrecorded".into();
        let attempt = ledger.dispatch(&orphan, None, builtin_decision(), AttemptScope::default()).unwrap();
        ledger.accepted(&attempt.key, None).unwrap();
        ledger.action_started(&attempt.key, "call-write", "digest", None).unwrap();
        let unrecorded = ledger.finish(&attempt.key, AttemptPhase::Failed, AttemptReport::default()).unwrap().key;
        let request: ReconcileRequest =
            serde_json::from_value(json!({ "key": unrecorded, "outcome": "failed", "evidence": "nothing was written" })).unwrap();
        let reply: Value = server.client.post_json("/v1/harness/attempts/reconcile", &request).await.unwrap();
        assert_eq!(reply["phase"], "failed");
        assert_eq!(ledger.attempt(&unrecorded).unwrap().unwrap().phase, AttemptPhase::Failed);

        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }
}
