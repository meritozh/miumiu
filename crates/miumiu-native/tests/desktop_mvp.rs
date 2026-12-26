#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use futures::stream;
use miumiu_contracts::approval::{ApprovalAnswer, ApprovalList, ApprovalResolution, ApprovalSource, ApprovalView};
use miumiu_contracts::daemon::{DAEMON_API_VERSION_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER};
use miumiu_contracts::harness::{
    AttemptKey, Candidate, DriverInputKind, DriverModes, DriverTraits, HarnessSelection, ReconcileOutcome, ReconcileRequest,
    RoutingDecision, SessionHarness, SessionHarnessUpdate, WorkspaceNeed,
};
use miumiu_contracts::permission::{ApprovalDecision, EffectiveMode, InteractionMode, RequestKind, RuntimeMode, RuntimeModes};
use miumiu_native::{DaemonConnection, DaemonHost, DesktopLanguage, LaunchState, SetupProviderOption};
use nsh_core::geometry::{Edges, Points, size};
use nsh_core::platform::{Environment, Idiom, Os};
use nsh_engine::{Bundle, EngineConfig};
use nsh_testing::Headless;
use serde_json::{Value, json};
use tempfile::TempDir;

static TEST_SERIAL: Mutex<()> = Mutex::new(());

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

trait HeadlessExt {
    fn wait_press(&mut self, target: &str);
    fn wait_type(&mut self, target: &str, text: &str);
}
impl HeadlessExt for Headless {
    fn wait_press(&mut self, target: &str) {
        self.wait_for(target).unwrap();
        self.press(target).unwrap();
    }
    fn wait_type(&mut self, target: &str, text: &str) {
        self.wait_for(target).unwrap();
        self.type_text(target, text).unwrap();
    }
}

fn model_json(id: &str, provider: &str, name: &str, reasoning: bool, selectable: bool) -> Value {
    json!({
        "info": {
            "id": id, "provider": provider, "name": name, "limit": { "context": 128000, "output": 16384 },
            "capabilities": { "tools": true, "reasoning": reasoning, "attachment": true, "modalities": { "input": ["text", "image"], "output": ["text"] } }
        },
        "source": "catalog", "selectable": selectable,
    })
}

fn provider_json(id: &str, label: &str, url: &str, model: &str, suffix: &str, unconfigured: bool) -> Value {
    json!({
        "id": id, "label": label, "usesSubscription": false, "defaultBaseUrl": url, "defaultModel": model,
        "baseUrl": if unconfigured { Value::Null } else { json!(url) }, "hasApiKey": !unconfigured,
        "apiKeyMasked": if unconfigured { Value::Null } else { json!(format!("sk-****{suffix}")) },
        "enabled": true, "authenticated": !unconfigured, "keySource": if unconfigured { "None" } else { "Config" },
    })
}

fn session_json(id: &str, title: &str, preview: &str, ts: u64, turn_count: usize, project_id: Value) -> Value {
    json!({
        "session_id": id, "title": title, "preview": preview, "source": "chat", "status": "idle",
        "turn_count": turn_count, "created_at_ts": ts, "updated_at_ts": ts, "project_id": project_id,
    })
}

fn memory_json(id: &str, class: &str, origin: &str, text: &str) -> Value {
    json!({ "id": id, "revision": 1, "class": class, "origin": origin, "state": "active", "text": text, "revisedAtMs": 1000, "sourceCount": 1 })
}

fn turn_item(run_id: &str, suffix: &str, seq: u64, start: u64, end: u64, content: Value) -> Value {
    json!({ "itemId": format!("{run_id}-{suffix}"), "sequence": seq, "revision": 1, "status": "completed", "startedAtTs": start, "completedAtTs": end, "content": content })
}

struct MockDaemonState {
    needs_setup: bool,
    appearance: String,
    language: DesktopLanguage,
    workspace_root: String,
    data_root: String,
    projects: Vec<Value>,
    sessions: Vec<Value>,
    turns_by_session: HashMap<String, Vec<Value>>,
    topics_by_session: HashMap<String, Vec<Value>>,
    chat_requests: Vec<Value>,
    topic_patches: Vec<(String, String, Value)>,
    chat_route: Value,
    models: Vec<Value>,
    providers_settings: Vec<Value>,
    route_updates: Vec<Value>,
    truncate_calls: Vec<(String, String)>,
    fork_calls: Vec<(String, Option<String>)>,
    settings_updates: Vec<Value>,
    project_seq: u64,
    session_seq: u64,
    run_seq: u64,
    layout: Option<Value>,
    /// `runtime` frames for `/v1/events`, as the daemon sends them.
    events: tokio::sync::broadcast::Sender<String>,
    /// What `/v1/bootstrap` hands out as the default session.
    default_session: String,
    /// Moves with each record written to the default session: names its purge digest.
    purge_round: u64,
    purge_posts: Vec<String>,
    memories: Vec<Value>,
    memory_requests: Vec<String>,
    /// What `/v1/approvals` lists, in miumiu-contracts' shape.
    approvals: Vec<ApprovalView>,
    /// The answers `POST /v1/approvals/{id}` took, decoded as `ApprovalAnswer`.
    approval_answers: Vec<(String, ApprovalDecision)>,
    /// The default session's own harness settings, and the attempt it waits on to be reconciled.
    session_harness: SessionHarness,
    awaiting_reconciliation: Option<AttemptKey>,
    /// The updates `POST /v1/sessions/{id}/harness` took, decoded as `SessionHarnessUpdate`.
    harness_updates: Vec<SessionHarnessUpdate>,
    /// The selections `POST /v1/harness/candidates` took, decoded as `HarnessSelection`.
    candidate_selections: Vec<HarnessSelection>,
    /// Whether each `/v1/events` subscription asked for `harness_changed`.
    events_harness: Vec<bool>,
    /// The reconciliations `POST /v1/harness/attempts/reconcile` took, decoded as `ReconcileRequest`.
    reconciliations: Vec<ReconcileRequest>,
    /// The default session's previous turn whose reply waits to be saved, and the messages queued
    /// behind it: the id each was sent with, and its text.
    awaiting_projection: Option<AttemptKey>,
    queued: Vec<(String, String)>,
    /// "Try now" and "Stop waiting" as the daemon took them: which, and the key decoded as `AttemptKey`.
    projection_actions: Vec<(&'static str, AttemptKey)>,
    /// The message ids `POST /v1/sessions/{id}/receipts/{message}/withdraw` took.
    withdrawals: Vec<String>,
    /// Ends the stream of a message the chat holds in the queue, once the owner stops it.
    held_stream: Option<tokio::sync::oneshot::Sender<()>>,
    /// Keeps that stream open past the cancel that withdraws its message, until the next cancel:
    /// a second Stop press lands before the stream's end reaches the app.
    held_stream_ends_late: bool,
    /// What each `POST /chat/{id}/cancel` answered.
    cancels: Vec<&'static str>,
}

impl MockDaemonState {
    fn new_with_mode(workspace_root: String, data_root: String, needs_setup: bool, unconfigured: bool) -> Self {
        Self {
            needs_setup,
            appearance: "system".into(),
            language: DesktopLanguage::System,
            workspace_root,
            data_root,
            projects: vec![],
            sessions: vec![session_json("sess-default", "Welcome chat", "", 1000, 0, Value::Null)],
            turns_by_session: HashMap::from([("sess-default".into(), vec![])]),
            topics_by_session: HashMap::new(),
            chat_requests: vec![],
            topic_patches: vec![],
            chat_route: if unconfigured { Value::Null } else { json!({ "provider": "moonshot", "model": "kimi-k3", "reasoningEffort": "high" }) },
            models: vec![model_json("kimi-k3", "moonshot", "Kimi K3", true, !unconfigured), model_json("gpt-4o-mini", "openai", "GPT-4o mini", false, !unconfigured)],
            providers_settings: vec![
                provider_json("moonshot", "Moonshot", "https://api.moonshot.cn/v1", "kimi-k3", "k3", unconfigured),
                provider_json("openai", "OpenAI", "https://api.openai.com/v1", "gpt-4o-mini", "oai", unconfigured),
            ],
            route_updates: vec![],
            truncate_calls: vec![],
            fork_calls: vec![],
            settings_updates: vec![],
            project_seq: 0,
            session_seq: 0,
            run_seq: 0,
            layout: None,
            events: tokio::sync::broadcast::channel(16).0,
            default_session: "sess-default".into(),
            purge_round: 0,
            purge_posts: vec![],
            memories: vec![
                memory_json("m1", "personal", "distilled", "The owner lives in Lyon"),
                memory_json("m2", "knowledge", "owner", "The Louvre is closed on Tuesdays"),
            ],
            memory_requests: vec![],
            approvals: vec![],
            approval_answers: vec![],
            session_harness: SessionHarness::default(),
            awaiting_reconciliation: None,
            harness_updates: vec![],
            candidate_selections: vec![],
            events_harness: vec![],
            reconciliations: vec![],
            awaiting_projection: None,
            queued: vec![],
            projection_actions: vec![],
            withdrawals: vec![],
            held_stream: None,
            held_stream_ends_late: false,
            cancels: vec![],
        }
    }

    /// The session harness view, as `GET /v1/sessions/{id}/harness` and `harness_changed` carry it.
    fn harness_view(&self) -> Value {
        // While an attempt waits, the latest turn is a later message the session refused.
        let latest = self.awaiting_reconciliation.as_ref().map(|_| json!({ "run_id": "run-later", "phase": "blocked" }));
        // The attempt is one of the session's own turns, not a child call's.
        let awaiting = self.awaiting_reconciliation.as_ref().map(|key| json!({ "key": key, "child": false }));
        // As src/daemon/harness.rs serializes a held reply; the queued messages wait for it.
        let hold = self.awaiting_projection.as_ref().map(|key| json!({
            "key": key, "failed": 2, "allowed": 12, "next_try_at_ms": 4_102_444_800_000_i64, "tried_at_ms": null,
            "abandoning": false, "last_error": "harness run record missing at <path>",
        }));
        let queued: Vec<Value> = self.queued.iter().enumerate().map(|(at, (message, _))| {
            let mut waits = hold.clone().unwrap_or_else(|| json!({}));
            waits["kind"] = json!(if at == 0 && hold.is_some() { "projection" } else { "earlier_input" });
            let receipt = json!({ "sessionId": "sess-default", "messageId": message, "requestId": format!("req-{message}"), "sequence": at, "kind": "followup", "delivery": { "phase": "pending" } });
            json!({ "receipt": receipt, "waits_for": waits })
        }).collect();
        json!({ "settings": self.session_harness, "latest": latest, "queued": queued, "awaiting_reconciliation": awaiting, "awaiting_projection": hold })
    }

    /// Pushes a daemon event to every `/v1/events` subscriber.
    fn push_event(&self, sequence: u64, payload: Value) {
        self.events.send(json!({ "sequence": sequence, "payload": payload }).to_string()).expect("a subscriber");
    }

    fn settings_snapshot(&self) -> Value {
        json!({ "appearance": self.appearance, "language": self.language, "workspaceRoot": self.workspace_root, "chatRoute": self.chat_route, "providers": self.providers_settings, "dataRoot": self.data_root })
    }
}

async fn read_layout(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Response {
    match state.lock().unwrap().layout.clone() {
        Some(record) => Json(record).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn put_layout(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(req): Json<Value>) -> Response {
    let mut s = state.lock().unwrap();
    let current = s.layout.as_ref().map_or(0, |v| v["revision"].as_u64().unwrap());
    if req["expectedRevision"] != current {
        return (StatusCode::CONFLICT, Json(json!({ "revision": current }))).into_response();
    }
    s.layout = Some(json!({ "revision": current + 1, "format": req["format"], "value": req["value"] }));
    Json(json!({ "revision": current + 1 })).into_response()
}

async fn bootstrap_handler(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Json<Value> {
    let s = state.lock().unwrap();
    let providers: Vec<Value> = s.providers_settings.iter().map(|p| {
        let pid = p["id"].as_str().unwrap_or("");
        let model_count = s.models.iter().filter(|m| m["info"]["provider"] == pid).count();
        json!({ "id": pid, "keySource": p["keySource"], "enabled": p["enabled"], "authenticated": p["authenticated"], "modelCount": model_count })
    }).collect();
    Json(json!({
        "bundleName": "standard", "compiledFeatures": ["knowledge/memory"],
        "dataRoot": s.data_root, "workspaceRoot": s.workspace_root, "defaultSessionId": s.default_session,
        "projects": s.projects, "sessions": s.sessions, "providers": providers, "models": s.models, "chatRoute": s.chat_route,
    }))
}

async fn get_settings_handler(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Json<Value> {
    Json(state.lock().unwrap().settings_snapshot())
}

async fn update_settings_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(req): Json<Value>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.settings_updates.push(req.clone());
    if let Some(app) = req.get("appearance").and_then(Value::as_str) {
        s.appearance = app.into();
    }
    if let Some(language) = req.get("language") {
        s.language = serde_json::from_value(language.clone()).expect("the desktop sends a language the daemon knows");
    }
    let mut first_authenticated: Option<(String, String)> = None;
    if let Some(patches) = req.get("providers").and_then(Value::as_object) {
        for (pid, patch) in patches {
            if let Some(entry) = s.providers_settings.iter_mut().find(|p| p["id"] == pid.as_str()) {
                let default_model = entry["defaultModel"].as_str().unwrap_or("").to_string();
                if let Some(key) = patch.get("apiKey").and_then(Value::as_str).map(str::trim).filter(|k| !k.is_empty()) {
                    let suffix: String = key.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
                    entry["hasApiKey"] = json!(true);
                    entry["authenticated"] = json!(true);
                    entry["apiKeyMasked"] = json!(format!("••••{suffix}"));
                    entry["keySource"] = json!("Config");
                }
                if entry["authenticated"] == json!(true) && first_authenticated.is_none() {
                    first_authenticated = Some((pid.clone(), default_model));
                }
            }
            for model in &mut s.models {
                if model["info"]["provider"] == pid.as_str() { model["selectable"] = json!(true); }
            }
        }
    }
    if let Some(route) = req.get("chatRoute").filter(|v| v.is_object()) {
        s.chat_route = route.clone();
    } else if s.chat_route.is_null() {
        if let Some((provider, model)) = first_authenticated {
            s.chat_route = json!({ "provider": provider, "model": model });
        }
    }
    Json(json!({ "saved": true, "restartRequired": false, "settings": s.settings_snapshot() }))
}

async fn verify_daemon_headers(req: Request, next: Next) -> Result<Response, StatusCode> {
    let cap = req.headers().get(MEMORY_OPERATOR_CAPABILITY_HEADER).and_then(|v| v.to_str().ok());
    let ver = req.headers().get(DAEMON_API_VERSION_HEADER).and_then(|v| v.to_str().ok());
    if cap != Some("test-cap") || ver != Some("2") { return Err(StatusCode::UNAUTHORIZED); }
    Ok(next.run(req).await)
}

async fn create_project_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(req): Json<Value>) -> Response {
    let mut s = state.lock().unwrap();
    s.project_seq += 1;
    let ts = 2000 + s.project_seq;
    let proj = json!({
        "id": format!("proj-{}", s.project_seq), "name": req.get("name").and_then(Value::as_str).unwrap_or("Untitled"),
        "workspaceRoot": req.get("workspaceRoot").cloned().unwrap_or(Value::Null),
        "instructions": req.get("instructions").cloned().unwrap_or(Value::Null), "createdAtTs": ts, "updatedAtTs": ts,
    });
    s.projects.push(proj.clone());
    (StatusCode::CREATED, Json(proj)).into_response()
}

async fn chat_new_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(req): Json<Value>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.session_seq += 1;
    let id = format!("sess-{}", s.session_seq);
    let summary = session_json(
        &id,
        req.get("title").and_then(Value::as_str).unwrap_or("New Chat"),
        "",
        3000 + s.session_seq,
        0,
        req.get("projectId").cloned().unwrap_or(Value::Null),
    );
    s.sessions.push(summary.clone());
    s.turns_by_session.insert(id.clone(), vec![]);
    Json(json!({ "ok": true, "sessionId": id, "session": summary }))
}

async fn load_session_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath(session_id): AxumPath<String>) -> Response {
    let s = state.lock().unwrap();
    let Some(listed) = s.sessions.iter().find(|x| x["session_id"] == session_id.as_str()) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "ok": false, "error": "unknown session" }))).into_response();
    };
    if let Some(at) = listed.get("expired_at_ts") {
        return Json(json!({ "sessionId": session_id, "conversations": [], "tools": [], "expiredAtTs": at })).into_response();
    }
    let turns = s.turns_by_session.get(&session_id).cloned().unwrap_or_default();
    Json(json!({ "sessionId": session_id, "conversations": turns })).into_response()
}

async fn session_history_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath(session_id): AxumPath<String>, Json(req): Json<Value>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    let mut removed = 0;
    if req.get("operation").and_then(Value::as_str) == Some("truncate_from") {
        let run_id = req.get("runId").and_then(Value::as_str).unwrap_or("");
        s.truncate_calls.push((session_id.clone(), run_id.into()));
        if let Some(turns) = s.turns_by_session.get_mut(&session_id) {
            if let Some(pos) = turns.iter().position(|t| t["runId"] == run_id) {
                removed = turns.len() - pos;
                turns.truncate(pos);
            }
        }
    }
    Json(json!({ "removedMessages": removed }))
}

async fn fork_session_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath(session_id): AxumPath<String>, Json(req): Json<Value>) -> Response {
    let mut s = state.lock().unwrap();
    s.session_seq += 1;
    let up_to = req.get("upToRunId").and_then(Value::as_str).map(str::to_string);
    s.fork_calls.push((session_id.clone(), up_to.clone()));
    let new_id = format!("sess-fork-{}", s.session_seq);
    let mut cloned_turns = s.turns_by_session.get(&session_id).cloned().unwrap_or_default();
    if let Some(pos) = up_to.and_then(|target| cloned_turns.iter().position(|t| t["runId"] == target)) {
        cloned_turns.truncate(pos + 1);
    }
    for turn in &mut cloned_turns { turn["sessionId"] = Value::String(new_id.clone()); }
    let parent_proj = s.sessions.iter().find(|x| x["session_id"] == session_id).and_then(|x| x.get("project_id").cloned()).unwrap_or(Value::Null);
    let summary = session_json(&new_id, "Forked Paris trip", "Forked turn", 4000 + s.session_seq, cloned_turns.len(), parent_proj);
    s.turns_by_session.insert(new_id, cloned_turns);
    s.sessions.push(summary.clone());
    (StatusCode::CREATED, Json(summary)).into_response()
}

async fn purge_preview_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath(session_id): AxumPath<String>) -> Json<Value> {
    let s = state.lock().unwrap();
    let memory = |id: &str, text: &str| json!({ "id": id, "revision": 1, "class": "personal", "origin": "distilled", "state": "active", "text": text, "revisedAtMs": 1000, "sourceCount": 1 });
    let mut memories = vec![memory("m1", "The owner lives in Lyon")];
    if s.purge_round > 0 {
        memories.push(memory("m2", "The owner moved to Paris"));
    }
    Json(json!({ "sessionId": session_id, "memories": memories, "forks": [], "blockers": [], "digest": format!("digest-{}", s.purge_round) }))
}

async fn purge_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath(session_id): AxumPath<String>, Json(req): Json<Value>) -> Response {
    let mut s = state.lock().unwrap();
    let digest = req["digest"].as_str().unwrap_or_default().to_owned();
    s.purge_posts.push(digest.clone());
    if digest != format!("digest-{}", s.purge_round) {
        let body = json!({ "ok": false, "code": "preview_changed", "error": "the session changed since the preview; preview it again" });
        return (StatusCode::CONFLICT, Json(body)).into_response();
    }
    // As the daemon does: the session goes, the list is pushed, and the next default is a fresh session.
    s.sessions.retain(|x| x["session_id"] != session_id.as_str());
    s.sessions.push(session_json("sess-rotated", "Fresh default", "", 60, 0, Value::Null));
    s.default_session = "sess-rotated".into();
    let listed = Value::Array(s.sessions.clone());
    let _ = s.events.send(json!({ "sequence": 10, "payload": { "event": "sessions_changed", "value": listed } }).to_string());
    Json(json!({ "sessionId": session_id, "memoriesErased": 1 })).into_response()
}

async fn list_memories_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Query(query): Query<HashMap<String, String>>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.memory_requests.push(format!("GET /v1/memories limit={}", query.get("limit").map(String::as_str).unwrap_or("")));
    let active: Vec<Value> = s.memories.iter().filter(|m| m["state"] == "active").cloned().collect();
    Json(json!({ "memories": active }))
}

async fn forget_memory_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath(id): AxumPath<String>, Query(query): Query<HashMap<String, String>>) -> Response {
    let mut s = state.lock().unwrap();
    s.memory_requests.push(format!("DELETE /v1/memories/{id} expectedRevision={}", query.get("expectedRevision").map(String::as_str).unwrap_or("")));
    let Some(memory) = s.memories.iter_mut().find(|m| m["id"] == id.as_str()) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "ok": false, "error": "unknown memory" }))).into_response();
    };
    memory["state"] = json!("forgotten");
    Json(memory.clone()).into_response()
}

async fn clear_memories_handler(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.memory_requests.push("POST /v1/memories/clear".into());
    let mut forgotten = 0;
    for memory in s.memories.iter_mut().filter(|m| m["state"] == "active" && m["origin"] == "distilled") {
        memory["state"] = json!("forgotten");
        forgotten += 1;
    }
    Json(json!({ "forgotten": forgotten }))
}

/// A command an attempt of `session` asks the owner about.
fn command_request(id: &str, session: &str, description: &str) -> ApprovalView {
    ApprovalView {
        id: id.into(),
        root_session_id: session.into(),
        session_id: session.into(),
        description: description.into(),
        source: ApprovalSource::Attempt {
            key: AttemptKey { run_id: format!("run-{id}"), attempt_id: "a-1".into(), fence: 1 },
            approval_id: format!("call-{id}"),
            kind: RequestKind::Command,
            work_id: None,
            expires_at_ms: 4_102_444_800_000,
        },
    }
}

async fn list_approvals_handler(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Json<ApprovalList> {
    Json(ApprovalList { approvals: state.lock().unwrap().approvals.clone() })
}

/// As the daemon answers a request where it waits: the body must be an
/// `ApprovalAnswer` (an unknown field is refused), and one that no longer
/// waits is a 404.
async fn answer_approval_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath(id): AxumPath<String>, Json(answer): Json<ApprovalAnswer>) -> Response {
    let mut s = state.lock().unwrap();
    s.approval_answers.push((id.clone(), answer.decision));
    let Some(at) = s.approvals.iter().position(|view| view.id == id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("approval {id} no longer waits") }))).into_response();
    };
    let view = s.approvals.remove(at);
    Json(ApprovalResolution { id, root_session_id: view.root_session_id, session_id: view.session_id, decision: Some(answer.decision) }).into_response()
}

async fn session_harness_handler(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Json<Value> {
    Json(state.lock().unwrap().harness_view())
}

/// As the daemon patches a session's settings: the body must be a `SessionHarnessUpdate`.
async fn update_session_harness_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(update): Json<SessionHarnessUpdate>) -> Json<SessionHarness> {
    let mut s = state.lock().unwrap();
    s.harness_updates.push(update.clone());
    s.session_harness = update.apply(s.session_harness.clone());
    Json(s.session_harness.clone())
}

/// MiuMiu's own harness for a selection: it has no reviewer, so it runs `auto` as approval-required.
fn builtin_candidate(selection: &HarnessSelection) -> Candidate {
    let requested = selection.runtime_mode;
    let fallback = requested == Some(RuntimeMode::Auto);
    Candidate {
        driver: "builtin".into(),
        traits: DriverTraits {
            in_process: true, observable: false, meters_model_calls: true, input: DriverInputKind::SessionWindow,
            workspace: WorkspaceNeed::Optional, resumes_native_thread: false,
            modes: DriverModes::Runtime(RuntimeModes::of(&[RuntimeMode::ApprovalRequired, RuntimeMode::AutoAcceptEdits, RuntimeMode::FullAccess])),
            needs_shell: false,
        },
        mode: EffectiveMode {
            runtime: if fallback { RuntimeMode::ApprovalRequired } else { requested.unwrap_or(RuntimeMode::FullAccess) },
            interaction: selection.interaction_mode.unwrap_or_default(),
            requested,
            fallback,
        },
        checkout_revision: None, model: None, profile: None, profile_id: "builtin".into(), version: "0.1.0".into(),
        profile_rev: "builtin-v1".into(), available: true, reason: None, detail: None, probed_at_ms: 1,
    }
}

async fn harness_candidates_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(selection): Json<HarnessSelection>) -> Json<RoutingDecision> {
    let mut s = state.lock().unwrap();
    let builtin = builtin_candidate(&selection);
    s.candidate_selections.push(selection);
    Json(RoutingDecision {
        policy_version: 1, host: "local".into(), advice: None, selected: Some("builtin".into()), reason: "builtin_default".into(),
        candidates: vec![builtin], workspace: None, profile_rev: None,
    })
}

/// As the daemon records the owner's reconciliation: the body must be a `ReconcileRequest`
/// (which names no actor), and the session no longer waits on the attempt.
async fn reconcile_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(request): Json<ReconcileRequest>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.awaiting_reconciliation = None;
    let reply = json!({ "key": request.key, "phase": request.outcome });
    s.reconciliations.push(request);
    Json(reply)
}

/// As the daemon takes "Try now" and "Stop waiting" for a held reply: the body must be an
/// `AttemptKey`, 404 when no reply of it waits. Given up, the turn ends and the session waits no more.
async fn projection_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, action: &'static str, key: AttemptKey) -> Response {
    let mut s = state.lock().unwrap();
    s.projection_actions.push((action, key.clone()));
    if s.awaiting_projection.as_ref() != Some(&key) {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "no reply of this attempt waits to be saved" }))).into_response();
    }
    if action == "retry" {
        return Json(json!({ "key": key })).into_response();
    }
    s.awaiting_projection = None;
    Json(json!({ "key": key, "outcome": "given_up" })).into_response()
}

async fn retry_projection_handler(state: State<Arc<Mutex<MockDaemonState>>>, Json(key): Json<AttemptKey>) -> Response {
    projection_handler(state, "retry", key).await
}

async fn abandon_projection_handler(state: State<Arc<Mutex<MockDaemonState>>>, Json(key): Json<AttemptKey>) -> Response {
    projection_handler(state, "abandon", key).await
}

/// As the daemon withdraws a queued message by the id it was sent with, giving back its text and
/// attachments (the mock's messages carry none).
async fn withdraw_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath((session_id, message)): AxumPath<(String, String)>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.withdrawals.push(message.clone());
    let at = s.queued.iter().position(|(queued, _)| *queued == message);
    let text = at.map(|at| s.queued.remove(at).1);
    let status = if text.is_some() { "withdrawn" } else { "idle" };
    let attachments = text.as_ref().map(|_| json!([]));
    Json(json!({ "sessionId": session_id, "messageId": message, "status": status, "text": text, "attachments": attachments }))
}

/// As the daemon's cancel: a message still queued is withdrawn (`withdrawn` once, `idle` after),
/// and its held stream ends, at this cancel or, with `held_stream_ends_late`, at the next.
async fn chat_cancel_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, AxumPath(session_id): AxumPath<String>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    let withdrew = s.held_stream.is_some() && !s.queued.is_empty();
    let status = if withdrew { "withdrawn" } else { "idle" };
    if withdrew {
        s.queued.clear();
    }
    if !(withdrew && s.held_stream_ends_late) {
        if let Some(end) = s.held_stream.take() {
            let _ = end.send(());
        }
    }
    s.cancels.push(status);
    Json(json!({ "ok": true, "sessionId": session_id, "status": status }))
}

async fn set_chat_route_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(req): Json<Value>) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.route_updates.push(req.clone());
    let mut route = json!({ "provider": req["provider"], "model": req["model"] });
    if let Some(effort) = req.get("reasoningEffort").filter(|v| !v.is_null()) { route["reasoningEffort"] = effort.clone(); }
    s.chat_route = route.clone();
    Json(json!({ "ok": true, "route": route }))
}

async fn session_topics_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath(session_id): AxumPath<String>,
) -> Json<Value> {
    let s = state.lock().unwrap();
    let topics = s.topics_by_session.get(&session_id).cloned().unwrap_or_default();
    let focus = topics.first().and_then(|t| t.get("topicId").cloned()).unwrap_or(Value::Null);
    Json(json!({ "sessionId": session_id, "focusTopicId": focus, "topics": topics }))
}

async fn update_session_topic_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath((session_id, topic_id)): AxumPath<(String, String)>,
    Json(req): Json<Value>,
) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.topic_patches.push((session_id.clone(), topic_id.clone(), req.clone()));
    let topics = s.topics_by_session.entry(session_id).or_default();
    if let Some(topic) = topics.iter_mut().find(|t| t["topicId"] == topic_id) {
        if let Some(ws) = req.get("workspaceRoot") {
            topic["workspaceRoot"] = ws.clone();
        }
        if let Some(status) = req.get("status") {
            topic["status"] = status.clone();
        }
        if let Some(title) = req.get("title") {
            topic["title"] = title.clone();
        }
        topic["revision"] = json!(topic["revision"].as_u64().unwrap_or(1) + 1);
        return Json(topic.clone());
    }
    Json(json!({ "topicId": topic_id }))
}

async fn workspace_files_handler(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
    let q = query.get("query").map(|v| v.to_lowercase()).unwrap_or_default();
    let mut files = vec!["A week in Paris.pdf", "paris_map.png", "notes.md"];
    if !q.is_empty() { files.retain(|f| f.to_lowercase().contains(&q)); }
    Json(json!({ "files": files }))
}

async fn chat_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Json(req): Json<Value>) -> Response {
    let session_id = req["sessionId"].as_str().unwrap_or("sess-default").to_string();
    assert!(req.get("text").is_none(), "POST /chat payload must translate text to message without keeping text: {req}");
    let prompt = req["message"].as_str().unwrap_or("").to_string();
    assert!(!prompt.is_empty(), "POST /chat missing message text: {req}");
    let attachments = req.get("attachments").cloned().unwrap_or_else(|| json!([]));

    // A message sent behind a held reply waits in the queue: the daemon's view lists it, and its
    // stream stays open until the owner stops it, which withdraws it.
    if prompt.contains("behind the held reply") {
        let (end, ended) = tokio::sync::oneshot::channel::<()>();
        {
            let mut s = state.lock().unwrap();
            s.chat_requests.push(req.clone());
            let message = req["messageId"].as_str().expect("the desktop names the message it sends").to_owned();
            s.queued.push((message, prompt.clone()));
            s.held_stream = Some(end);
            let view = s.harness_view();
            s.push_event(90, json!({ "event": "harness_changed", "value": view }));
        }
        let withdrawn = stream::once(async move {
            let _ = ended.await;
            Ok::<_, std::convert::Infallible>(Event::default().event("error").data("cancelled before queued input started"))
        });
        let mut resp = Sse::new(withdrawn).keep_alive(KeepAlive::default()).into_response();
        resp.headers_mut().insert("x-miumiu-request-id", axum::http::HeaderValue::from_static("req-held-behind"));
        return resp;
    }
    let asked = prompt.contains("needs approval").then(|| command_request("chatasked001", &session_id, "shell · make deploy"));
    let (run_id, reply_text) = {
        let mut s = state.lock().unwrap();
        s.chat_requests.push(req.clone());
        s.approvals.extend(asked.clone());
        s.run_seq += 1;
        let run_id = format!("run-{}", s.run_seq);
        let ws = Path::new(&s.workspace_root);
        let outside = ws.parent().unwrap().join("outside");
        let reply = format!(
            "Response for \"{prompt}\": Open `{}` and inspect `{}` (ignore ![secret]({}) and [secret]({})).",
            ws.join("A week in Paris.pdf").display(), ws.join("paris_map.png").display(),
            outside.join("secret_leak.png").display(), outside.join("secret_note.txt").display(),
        );
        let turn = json!({
            "schemaVersion": 1, "sessionId": session_id, "runId": run_id, "runKind": "chat",
            "status": "completed", "disposition": "visible", "startedAtTs": 1000, "completedAtTs": 10000, "elapsedMs": 9000, "error": null,
            "items": [
                turn_item(&run_id, "user", 1, 1000, 1000, json!({ "type": "user_message", "text": prompt, "attachments": attachments })),
                turn_item(&run_id, "reason", 2, 1000, 4000, json!({ "type": "reasoning", "text": "Planned landmarks, cafes, and Seine stroll." })),
                turn_item(&run_id, "tool", 3, 4000, 8000, json!({ "type": "tool_call", "tool_call_id": format!("{run_id}-tc1"), "tool_name": "export_itinerary", "category": "change", "summary": "Generated PDF itinerary and illustrated map" })),
                turn_item(&run_id, "assistant", 4, 8000, 10000, json!({ "type": "assistant_message", "text": reply })),
            ]
        });
        s.turns_by_session.entry(session_id).or_default().push(turn);
        (run_id, reply)
    };

    let mut events: Vec<Result<Event, std::convert::Infallible>> = vec![
        Ok(Event::default().event("turn_start").data(json!({ "runId": run_id }).to_string())),
        Ok(Event::default().event("reasoning").data("Planned landmarks, cafes, and Seine stroll.")),
    ];
    // As the daemon's chat stream carries the requests its turn asks.
    events.extend(asked.map(|view| Ok(Event::default().event("approval_requested").data(serde_json::to_string(&view).unwrap()))));
    events.extend([
        Ok(Event::default().event("text_delta").data(reply_text)),
        Ok(Event::default().event("done").data("[DONE]")),
    ]);
    let mut resp = Sse::new(stream::iter(events)).keep_alive(KeepAlive::default()).into_response();
    resp.headers_mut().insert("x-miumiu-request-id", axum::http::HeaderValue::from_str(&format!("req-{run_id}")).unwrap());
    resp
}

async fn events_handler(State(state): State<Arc<Mutex<MockDaemonState>>>, Query(query): Query<HashMap<String, String>>) -> Sse<impl futures::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let frames = {
        let mut s = state.lock().unwrap();
        s.events_harness.push(query.get("harness").is_some_and(|v| v == "true"));
        s.events.subscribe()
    };
    let events = stream::unfold(frames, |mut frames| async move {
        loop {
            match frames.recv().await {
                Ok(data) => return Some((Ok(Event::default().event("runtime").data(data)), frames)),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(events).keep_alive(KeepAlive::default())
}

struct TestHost { conn: DaemonConnection, state: Arc<Mutex<MockDaemonState>> }
impl DaemonHost for TestHost {
    fn launch_state(&self) -> anyhow::Result<LaunchState> {
        let s = self.state.lock().unwrap();
        Ok(LaunchState {
            needs_setup: s.needs_setup, appearance: s.appearance.clone(), language: s.language, data_root: self.conn.data_root.clone(),
            setup_providers: vec![SetupProviderOption {
                id: "openai".into(), label: "OpenAI".into(), uses_subscription: false,
                default_base_url: "https://api.openai.com/v1".into(), default_model: "gpt-4o".into(),
            }],
        })
    }
    fn ensure_daemon(&self) -> anyhow::Result<DaemonConnection> { Ok(self.conn.clone()) }
    fn submit_setup(&self, _: Value) -> anyhow::Result<Value> { self.state.lock().unwrap().needs_setup = false; Ok(json!({ "saved": true, "restartRequired": false })) }
    fn skip_setup(&self) -> anyhow::Result<Value> { self.state.lock().unwrap().needs_setup = false; Ok(json!({ "saved": true, "restartRequired": false })) }
}

struct TestHarness { _temp: TempDir, _rt: tokio::runtime::Runtime, state: Arc<Mutex<MockDaemonState>>, app: Headless }

fn compiled_desktop_bundle() -> &'static Bundle {
    static BUNDLE: OnceLock<Bundle> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../desktop/App.tsx");
        nsh_testing::compile_tsx(&entry, &[nsh_base::registry(), miumiu_native::registry()]).expect("compile desktop/App.tsx bundle")
    })
}

fn spawn_test_app_with(needs_setup: bool, unconfigured: bool) -> TestHarness {
    spawn_configured_test_app(needs_setup, unconfigured, |_| {})
}

/// As [`spawn_test_app_with`], with the mock daemon's state adjusted before the app launches.
fn spawn_configured_test_app(needs_setup: bool, unconfigured: bool, configure: impl FnOnce(&mut MockDaemonState)) -> TestHarness {
    let temp = tempfile::tempdir().expect("tempdir");
    let (ws, outside) = (temp.path().join("workspace"), temp.path().join("outside"));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    for (p, data) in [
        (ws.join("A week in Paris.pdf"), b"%PDF-1.4\n".as_slice()), (ws.join("paris_map.png"), TINY_PNG),
        (ws.join("notes.md"), b"# Paris notes\n".as_slice()), (outside.join("secret_leak.png"), TINY_PNG), (outside.join("secret_note.txt"), b"top secret\n".as_slice()),
    ] { std::fs::write(p, data).unwrap(); }

    let mut daemon_state = MockDaemonState::new_with_mode(
        ws.to_string_lossy().into_owned(), temp.path().to_string_lossy().into_owned(), needs_setup, unconfigured,
    );
    configure(&mut daemon_state);
    let state = Arc::new(Mutex::new(daemon_state));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let router = Router::new()
        .route("/v1/bootstrap", get(bootstrap_handler))
        .route("/v1/desktop/layout", get(read_layout).put(put_layout))
        .route("/v1/settings", get(get_settings_handler).post(update_settings_handler))
        .route("/v1/projects", post(create_project_handler))
        .route("/chat/new", post(chat_new_handler))
        .route("/chat", post(chat_handler))
        .route("/v1/sessions/{session_id}", get(load_session_handler))
        .route("/v1/sessions/{session_id}/topics", get(session_topics_handler))
        .route("/v1/sessions/{session_id}/topics/{topic_id}", patch(update_session_topic_handler))
        .route("/v1/sessions/{session_id}/history", post(session_history_handler))
        .route("/v1/sessions/{session_id}/fork", post(fork_session_handler))
        .route("/v1/sessions/{session_id}/purge", get(purge_preview_handler).post(purge_handler))
        .route("/v1/memories", get(list_memories_handler))
        .route("/v1/memories/clear", post(clear_memories_handler))
        .route("/v1/memories/{id}", axum::routing::delete(forget_memory_handler))
        .route("/v1/models/chat-route", post(set_chat_route_handler))
        .route("/v1/workspace/files", get(workspace_files_handler))
        .route("/v1/events", get(events_handler))
        .route("/v1/approvals", get(list_approvals_handler))
        .route("/v1/sessions/{session_id}/harness", get(session_harness_handler).post(update_session_harness_handler))
        .route("/v1/harness/candidates", post(harness_candidates_handler))
        .route("/v1/harness/attempts/reconcile", post(reconcile_handler))
        .route("/v1/harness/attempts/retry-projection", post(retry_projection_handler))
        .route("/v1/harness/attempts/abandon-projection", post(abandon_projection_handler))
        .route("/v1/sessions/{session_id}/receipts/{message}/withdraw", post(withdraw_handler))
        .route("/chat/{session_id}/cancel", post(chat_cancel_handler))
        .route("/v1/approvals/{id}", post(answer_approval_handler))
        .layer(middleware::from_fn(verify_daemon_headers))
        .with_state(state.clone());

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    });
    let conn = DaemonConnection { base_url: format!("http://{addr}"), auth_token: None, memory_operator_capability: "test-cap".into(), data_root: temp.path().to_string_lossy().into_owned() };
    miumiu_native::install_host(Arc::new(TestHost { conn, state: state.clone() }));

    let mut env = Environment::default();
    env.os = Os::MacOs;
    env.idiom = Idiom::Desktop;
    env.file_requests = true;
    env.window = size(Points(1280.0), Points(800.0));
    env.title_bar = Edges { top: Points(44.0), right: Points(0.0), bottom: Points(0.0), left: Points(78.0) };

    let config = EngineConfig {
        viewport: size(Points(1280.0), Points(800.0)), environment: env,
        ui_sets: vec![nsh_base::registry(), miumiu_native::registry()], ..EngineConfig::new(compiled_desktop_bundle().clone())
    };
    TestHarness { _temp: temp, _rt: rt, state, app: Headless::start(config).expect("start headless NSH engine") }
}

#[test]
fn onboarding_projects_models_inspector_and_theme_work() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(true, false);

    h.app.wait_for("Welcome to MiuMiu").unwrap();
    h.app.type_text("id:onboarding-apikey-input", "sk-test-123").unwrap();
    h.app.press("id:onboarding-submit-btn").unwrap();
    h.app.wait_for("New Project").unwrap();
    assert!(h.app.screen().shows("Welcome chat") && !h.state.lock().unwrap().needs_setup);

    for text in h.app.screen().texts() {
        let lower = text.to_lowercase();
        assert!(!lower.contains("dictate") && !lower.contains("microphone"), "unexpected voice UI text: {text}");
    }

    h.app.press("id:new-project-btn").unwrap();
    h.app.wait_type("id:project-name-input", "Paris trip");
    h.app.press("id:project-save-btn").unwrap();
    h.app.wait_for("Paris trip").unwrap();

    let project_id = h.state.lock().unwrap().projects[0]["id"].as_str().unwrap().to_string();
    h.app.press(&format!("id:project-new-chat-{project_id}")).unwrap();
    h.app.wait_for("id:active-project-caption").unwrap();
    assert!(h.app.screen().matches("id:active-project-caption").unwrap());

    h.app.wait_for("Kimi K3").unwrap();
    h.app.wait_for("High").unwrap();
    h.app.press("id:model-picker-btn").unwrap();
    h.app.wait_press("id:effort-max");
    h.app.wait_for("Max").unwrap();
    h.app.press("id:model-option-gpt-4o-mini").unwrap();
    h.app.wait_for("GPT-4o mini").unwrap();
    h.app.wait_for_gone("id:composer-effort-label", Duration::from_secs(3)).unwrap();

    let updates = h.state.lock().unwrap().route_updates.clone();
    assert!(updates.iter().any(|u| u["provider"] == "moonshot" && u["model"] == "kimi-k3" && u["reasoningEffort"] == "max"));
    assert!(updates.iter().any(|u| u["provider"] == "openai" && u["model"] == "gpt-4o-mini" && u.get("reasoningEffort").is_none()));

    assert!(!h.app.screen().matches("id:inspector-drawer").unwrap());
    h.app.press("id:inspector-toggle-btn").unwrap();
    h.app.wait_for("id:inspector-drawer").unwrap();
    h.app.wait_for("notes.md").unwrap();
    h.app.type_text("id:inspector-file-search", "pdf").unwrap();
    h.app.wait_for_gone("notes.md", Duration::from_secs(3)).unwrap();
    assert!(h.app.screen().shows("A week in Paris.pdf"));
    h.app.press("id:inspector-toggle-btn").unwrap();
    h.app.wait_for_gone("id:inspector-drawer", Duration::from_secs(3)).unwrap();

    h.app.press("id:settings-btn").unwrap();
    h.app.wait_press("id:appearance-light");
    h.app.press("id:appearance-dark").unwrap();
    h.app.press("id:appearance-system").unwrap();
    h.app.wait_until("appearance settings persisted", Duration::from_secs(3), |_| {
        let updates = &h.state.lock().unwrap().settings_updates;
        updates.iter().any(|u| u["appearance"] == "light") && updates.iter().any(|u| u["appearance"] == "dark") && updates.iter().any(|u| u["appearance"] == "system")
    }).unwrap();
}

#[test]
fn chat_streaming_worked_toggle_artifacts_copy_edit_and_fork() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);

    h.app.wait_type("id:composer-input", "Turn my saved places into a relaxed Paris trip");
    h.app.press("id:send-btn").unwrap();
    h.app.wait_for("Worked for 9s").unwrap();
    h.app.wait_for("A week in Paris.pdf").unwrap();
    h.app.wait_for("id:artifact-image-run-1-0").unwrap();
    assert!(!h.app.screen().matches("id:artifact-image-run-1-1").unwrap() && !h.app.screen().matches("id:artifact-file-run-1-1").unwrap());
    assert!(!h.app.screen().shows("secret_leak.png") && !h.app.screen().shows("secret_note.txt"));

    h.app.press("id:worked-toggle-run-1").unwrap();
    h.app.wait_for("Planned landmarks, cafes, and Seine stroll.").unwrap();
    assert!(h.app.screen().shows("export_itinerary"));

    h.app.press("id:artifact-file-run-1-0").unwrap();
    h.app.wait_until("file open request recorded", Duration::from_secs(3), |s| !s.file_requests().is_empty()).unwrap();
    h.app.press("id:copy-assistant-run-1").unwrap();
    h.app.wait_until("clipboard populated", Duration::from_secs(3), |s| s.clipboard().is_some_and(|c| c.contains("Response for \"Turn my saved places"))).unwrap();

    h.app.press("id:edit-turn-run-1").unwrap();
    h.app.wait_for("id:edit-turn-input").unwrap();
    h.app.clear("id:edit-turn-input").unwrap();
    h.app.type_text("id:edit-turn-input", "Focus on art museums instead").unwrap();
    h.app.press("id:edit-resubmit-btn").unwrap();
    h.app.wait_for("Focus on art museums instead").unwrap();
    assert!(h.state.lock().unwrap().truncate_calls.contains(&("sess-default".into(), "run-1".into())));

    h.app.press("id:fork-turn-run-2").unwrap();
    h.app.wait_for("Forked Paris trip").unwrap();
    assert!(h.state.lock().unwrap().fork_calls.contains(&("sess-default".into(), Some("run-2".into()))));
}

#[test]
fn onboarding_skip_enters_workspace_and_configures_provider_in_settings() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(true, true);

    h.app.wait_for("Welcome to MiuMiu").unwrap();
    h.app.press("id:onboarding-skip-btn").unwrap();
    h.app.wait_for("id:open-settings-cta").unwrap();
    assert!(!h.state.lock().unwrap().needs_setup);
    assert!(h.app.screen().shows("Configure model") && h.app.screen().shows("Open Settings"));

    h.app.press("id:open-settings-cta").unwrap();
    h.app.wait_type("id:provider-key-openai", "sk-later-1234");
    h.app.press("id:save-settings-btn").unwrap();
    h.app.wait_for("Settings saved.").unwrap();

    h.app.press("id:settings-back-btn").unwrap();
    h.app.wait_for("GPT-4o mini").unwrap();
    assert!(!h.app.screen().matches("id:open-settings-cta").unwrap());
}

#[test]
fn session_topics_badges_reply_pill_and_inspector_workspace_override_work() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);

    let topic_a = "11111111-1111-4111-8111-111111111111";
    let topic_b = "22222222-2222-4222-8222-222222222222";
    let topic_c = "33333333-3333-4333-8333-333333333333";
    {
        let mut s = h.state.lock().unwrap();
        s.topics_by_session.insert(
            "sess-default".into(),
            vec![
                json!({
                    "topicId": topic_a, "sessionId": "sess-default", "revision": 1,
                    "title": "Storage Refactor", "status": "active",
                    "linkedWorks": ["work_1"], "pendingAttention": null,
                    "createdAtTs": 100, "updatedAtTs": 200
                }),
                json!({
                    "topicId": topic_b, "sessionId": "sess-default", "revision": 1,
                    "title": "UI Polish", "status": "waiting_user",
                    "linkedWorks": [], "pendingAttention": { "prompt": "Confirm contrast" },
                    "createdAtTs": 150, "updatedAtTs": 250
                }),
                json!({
                    "topicId": topic_c, "sessionId": "sess-default", "revision": 1,
                    "title": "Docs Cleanup", "status": "active",
                    "linkedWorks": [], "pendingAttention": null,
                    "createdAtTs": 120, "updatedAtTs": 180
                }),
            ],
        );
        s.turns_by_session.insert(
            "sess-default".into(),
            vec![
                json!({
                    "schemaVersion": 1, "sessionId": "sess-default", "runId": "run-a", "runKind": "chat",
                    "topicId": topic_a, "status": "completed", "disposition": "visible",
                    "startedAtTs": 100, "completedAtTs": 110, "elapsedMs": 1000, "error": null,
                    "items": [
                        turn_item("run-a", "user", 1, 100, 100, json!({ "type": "user_message", "text": "Refactor storage" })),
                        turn_item("run-a", "assistant", 2, 105, 110, json!({ "type": "assistant_message", "text": "Storage plan ready." }))
                    ]
                }),
                json!({
                    "schemaVersion": 1, "sessionId": "sess-default", "runId": "run-b-notice", "runKind": "chat",
                    "topicId": topic_b, "status": "completed", "disposition": "visible",
                    "startedAtTs": 200, "completedAtTs": 201, "elapsedMs": 100, "error": null,
                    "items": [
                        turn_item("run-b-notice", "notice", 3, 200, 201, json!({ "type": "notice", "level": "info", "text": "Work needs answer on contrast" }))
                    ]
                }),
            ],
        );
    }

    // Trigger session reload by selecting the session in sidebar
    h.app.wait_press("id:session-row-sess-default");
    h.app.wait_for("id:turn-topic-badge-run-a").unwrap();
    assert!(h.app.screen().shows("Storage Refactor"));
    assert!(h.app.screen().shows("UI Polish"));

    // Click Reply to topic on notice card -> composer pill shows -> send includes topicId & replyToItemId
    h.app.wait_press("id:reply-notice-run-b-notice-notice");
    h.app.wait_for("id:composer-reply-pill").unwrap();
    assert!(h.app.screen().shows("Replying to: UI Polish"));
    h.app.wait_type("id:composer-input", "Use high contrast");
    h.app.press("id:send-btn").unwrap();
    h.app.wait_until("targeted chat recorded", Duration::from_secs(3), |_| {
        !h.state.lock().unwrap().chat_requests.is_empty()
    }).unwrap();
    let req = h.state.lock().unwrap().chat_requests[0].clone();
    assert_eq!(req["topicId"], topic_b);
    assert_eq!(req["replyToItemId"], "run-b-notice-notice");

    // Open Inspector -> verify topics + pending attention + workspace override PATCH
    h.app.press("id:inspector-toggle-btn").unwrap();
    h.app.wait_for("id:inspector-topics-section").unwrap();
    assert!(h.app.screen().shows("Attention: Confirm contrast"));

    h.app.press(&format!("id:inspector-topic-ws-toggle-{topic_a}")).unwrap();
    h.app.wait_type(&format!("id:inspector-topic-ws-input-{topic_a}"), "/tmp/topic-a-ws");
    h.app.press(&format!("id:inspector-topic-ws-save-{topic_a}")).unwrap();
    h.app.wait_for(&format!("id:inspector-topic-ws-label-{topic_a}")).unwrap();
    h.app.wait_for(&format!("id:inspector-topic-focused-{topic_a}")).unwrap();

    // Patching non-focused active topic_c updates its workspace without stealing focus from topic_a
    h.app.press(&format!("id:inspector-topic-ws-toggle-{topic_c}")).unwrap();
    h.app.wait_type(&format!("id:inspector-topic-ws-input-{topic_c}"), "/tmp/topic-c-ws");
    h.app.press(&format!("id:inspector-topic-ws-save-{topic_c}")).unwrap();
    h.app.wait_for(&format!("id:inspector-topic-ws-label-{topic_c}")).unwrap();
    h.app.wait_for(&format!("id:inspector-topic-focused-{topic_a}")).unwrap();
    h.app.wait_for(&format!("id:inspector-topic-unfocused-{topic_c}")).unwrap();

    let patches = h.state.lock().unwrap().topic_patches.clone();
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[0].1, topic_a);
    assert_eq!(patches[0].2["workspaceRoot"], "/tmp/topic-a-ws");
    assert_eq!(patches[1].1, topic_c);
    assert_eq!(patches[1].2["workspaceRoot"], "/tmp/topic-c-ws");
}

#[test]
fn session_list_events_mark_expired_sessions_and_follow_a_vanished_one() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);
    h.state.lock().unwrap().sessions.push(json!({
        "session_id": "sess-old", "title": "Old trip", "preview": "", "source": "chat", "status": "completed",
        "turn_count": 2, "created_at_ts": 10, "updated_at_ts": 10, "project_id": null, "expired_at_ts": 20,
    }));
    h.app.wait_type("id:composer-input", "Draft before expiry");
    h.app.wait_until("the app follows the event stream", Duration::from_secs(3), |_| h.state.lock().unwrap().events.receiver_count() > 0).unwrap();
    assert!(h.app.screen().enabled("id:composer-input").unwrap());

    // The open session expires: the pushed list marks it, and the open view follows.
    {
        let mut s = h.state.lock().unwrap();
        s.sessions[0]["expired_at_ts"] = json!(30);
        let listed = Value::Array(s.sessions.clone());
        s.push_event(1, json!({ "event": "sessions_changed", "value": listed }));
    }
    h.app.wait_for("id:session-expired-sess-default").unwrap();
    h.app.wait_for("id:expired-session-placeholder").unwrap();
    assert!(h.app.screen().shows("Old trip") && h.app.screen().matches("id:session-expired-sess-old").unwrap());
    assert!(!h.app.screen().enabled("id:composer-input").unwrap() && !h.app.screen().enabled("id:send-btn").unwrap());
    assert!(h.state.lock().unwrap().chat_requests.is_empty());

    // A session the list does not yet show as expired still opens empty when its snapshot says so.
    {
        let mut s = h.state.lock().unwrap();
        s.sessions.push(session_json("sess-stale", "Stale list", "", 5, 1, Value::Null));
        let listed = Value::Array(s.sessions.clone());
        s.push_event(2, json!({ "event": "sessions_changed", "value": listed }));
    }
    h.app.wait_press("id:session-row-sess-stale");
    h.app.wait_until("the stale session shows as open", Duration::from_secs(3), |s| !s.matches("id:expired-session-placeholder").unwrap_or(true)).unwrap();
    h.state.lock().unwrap().sessions.last_mut().unwrap()["expired_at_ts"] = json!(40);
    h.app.press("id:session-row-sess-default").unwrap();
    h.app.wait_press("id:session-row-sess-stale");
    h.app.wait_for("id:session-expired-sess-stale").unwrap();
    h.app.wait_for("id:expired-session-placeholder").unwrap();

    // Purged elsewhere (the CLI): the open session leaves the list and is gone,
    // so the app opens the default session the daemon hands out now.
    {
        let mut s = h.state.lock().unwrap();
        s.sessions.retain(|x| x["session_id"] != "sess-stale");
        s.sessions.push(session_json("sess-rotated", "Fresh default", "", 50, 0, Value::Null));
        s.default_session = "sess-rotated".into();
        let listed = Value::Array(s.sessions.clone());
        s.push_event(3, json!({ "event": "sessions_changed", "value": listed }));
    }
    h.app.wait_for_gone("id:session-row-sess-stale", Duration::from_secs(3)).unwrap();
    h.app.wait_for_gone("id:expired-session-placeholder", Duration::from_secs(3)).unwrap();
    assert!(h.app.screen().enabled("id:composer-input").unwrap());
    h.app.wait_type("id:composer-input", "Hello fresh default");
    h.app.press("id:send-btn").unwrap();
    h.app.wait_until("chat sent to the fresh default", Duration::from_secs(3), |_| !h.state.lock().unwrap().chat_requests.is_empty()).unwrap();
    assert_eq!(h.state.lock().unwrap().chat_requests[0]["sessionId"], "sess-rotated");
}

#[test]
fn purging_a_session_rechecks_a_changed_preview_and_opens_the_new_default() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);

    h.app.wait_press("id:purge-session-btn");
    h.app.wait_for("id:purge-dialog").unwrap();
    h.app.wait_for("The owner lives in Lyon").unwrap();
    assert!(h.app.screen().enabled("id:purge-confirm-btn").unwrap());

    // A record lands after the preview: the daemon refuses its digest (409), and
    // the app shows the preview as it is now.
    h.state.lock().unwrap().purge_round += 1;
    h.app.press("id:purge-confirm-btn").unwrap();
    h.app.wait_for("id:purge-notice").unwrap();
    h.app.wait_for("The owner moved to Paris").unwrap();
    assert!(h.app.screen().matches("id:session-row-sess-default").unwrap());

    h.app.press("id:purge-confirm-btn").unwrap();
    h.app.wait_for_gone("id:purge-dialog", Duration::from_secs(3)).unwrap();
    assert_eq!(h.state.lock().unwrap().purge_posts, ["digest-0", "digest-1"]);
    h.app.wait_for("id:session-row-sess-rotated").unwrap();
    h.app.wait_for_gone("id:session-row-sess-default", Duration::from_secs(3)).unwrap();

    // The app now chats in the fresh default session.
    h.app.wait_type("id:composer-input", "Hello again");
    h.app.press("id:send-btn").unwrap();
    h.app.wait_until("chat sent to the fresh default", Duration::from_secs(3), |_| !h.state.lock().unwrap().chat_requests.is_empty()).unwrap();
    assert_eq!(h.state.lock().unwrap().chat_requests[0]["sessionId"], "sess-rotated");
}

#[test]
fn the_memories_view_forgets_and_clears_through_the_native_client() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);

    h.app.wait_press("id:memories-btn");
    h.app.wait_for("The owner lives in Lyon").unwrap();
    assert!(h.app.screen().shows("The Louvre is closed on Tuesdays"));

    h.app.press("id:memory-forget-btn-m2").unwrap();
    h.app.wait_for_gone("id:memory-m2", Duration::from_secs(3)).unwrap();
    h.app.press("id:memories-clear-btn").unwrap();
    h.app.wait_press("id:memories-clear-confirm-btn");
    h.app.wait_for("Distilled memories forgotten: 1.").unwrap();
    h.app.wait_for_gone("id:memory-m1", Duration::from_secs(3)).unwrap();

    let requests = h.state.lock().unwrap().memory_requests.clone();
    assert_eq!(requests, [
        "GET /v1/memories limit=100",
        "DELETE /v1/memories/m2 expectedRevision=1",
        "GET /v1/memories limit=100",
        "POST /v1/memories/clear",
        "GET /v1/memories limit=100",
    ]);
}

#[test]
fn the_saved_language_shows_at_launch_and_the_setting_switches_it_through_the_native_client() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_configured_test_app(false, false, |s| s.language = DesktopLanguage::Zh);

    // The launch state's language, on an English system.
    h.app.wait_for("新建项目").unwrap();
    assert!(h.app.screen().shows("设置") && !h.app.screen().shows("New Project"));

    h.app.press("id:settings-btn").unwrap();
    h.app.wait_press("id:language-en");
    h.app.wait_for("Appearance").unwrap();
    assert!(h.app.screen().shows("Language") && !h.app.screen().shows("外观"));
    h.app.wait_until("language saved", Duration::from_secs(3), |_| h.state.lock().unwrap().language == DesktopLanguage::En).unwrap();

    h.app.press("id:language-zh").unwrap();
    h.app.wait_for("语言").unwrap();
    h.app.wait_until("language saved", Duration::from_secs(3), |_| h.state.lock().unwrap().language == DesktopLanguage::Zh).unwrap();
    let saved: Vec<Value> = h.state.lock().unwrap().settings_updates.iter().map(|u| u["language"].clone()).collect();
    assert_eq!(saved, [json!("en"), json!("zh")]);
}

#[test]
fn approvals_from_either_stream_show_in_their_session_are_answered_by_id_and_counted() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);
    h.app.wait_for("id:composer-input").unwrap();
    h.app.wait_until("the app follows the event stream", Duration::from_secs(3), |_| h.state.lock().unwrap().events.receiver_count() > 0).unwrap();

    // A request of the open session, as its `/v1/events` stream announces it.
    let asked = command_request("asked0000001", "sess-default", "shell · cargo test");
    {
        let mut s = h.state.lock().unwrap();
        s.approvals.push(asked.clone());
        s.push_event(1, json!({ "event": "approval_requested", "value": asked }));
        s.push_event(2, json!({ "event": "approvals_changed" }));
    }
    h.app.wait_for("id:approval-card-asked0000001").unwrap();
    assert!(h.app.screen().shows("shell · cargo test") && h.app.screen().matches("id:session-pending-sess-default").unwrap());
    h.app.wait_for("id:sidebar-pending").unwrap();

    h.app.press("id:approval-accept-asked0000001").unwrap();
    h.app.wait_for_gone("id:approval-card-asked0000001", Duration::from_secs(3)).unwrap();
    assert_eq!(h.state.lock().unwrap().approval_answers, [("asked0000001".to_owned(), ApprovalDecision::Accept)]);
    h.app.wait_for_gone("id:sidebar-pending", Duration::from_secs(3)).unwrap();

    // Another session's request: this stream only hears that the list changed.
    {
        let mut s = h.state.lock().unwrap();
        s.sessions.push(session_json("sess-other", "Other chat", "", 5, 1, Value::Null));
        let listed = Value::Array(s.sessions.clone());
        s.approvals.push(command_request("elsewhere001", "sess-other", "shell · ls"));
        s.push_event(3, json!({ "event": "sessions_changed", "value": listed }));
        s.push_event(4, json!({ "event": "approvals_changed" }));
    }
    h.app.wait_for("id:session-pending-sess-other").unwrap();
    assert!(!h.app.screen().matches("id:approval-card-elsewhere001").unwrap());

    // A turn's own request arrives on its `/chat` stream and stays until it is answered.
    h.app.wait_type("id:composer-input", "Deploy it, this needs approval");
    h.app.press("id:send-btn").unwrap();
    h.app.wait_for("id:approval-card-chatasked001").unwrap();
    h.app.wait_for("Worked for 9s").unwrap();
    assert!(h.app.screen().matches("id:approval-card-chatasked001").unwrap());

    // Answered elsewhere: its resolution takes it away.
    {
        let mut s = h.state.lock().unwrap();
        let view = s.approvals.iter().position(|v| v.id == "chatasked001").map(|at| s.approvals.remove(at)).unwrap();
        let resolution = ApprovalResolution { id: view.id, root_session_id: view.root_session_id, session_id: view.session_id, decision: Some(ApprovalDecision::Decline) };
        s.push_event(5, json!({ "event": "approval_resolved", "value": resolution }));
        s.push_event(6, json!({ "event": "approvals_changed" }));
    }
    h.app.wait_for_gone("id:approval-card-chatasked001", Duration::from_secs(3)).unwrap();
    assert!(h.app.screen().matches("id:session-pending-sess-other").unwrap());
}

#[test]
fn a_sessions_mode_is_set_through_the_native_client_and_follows_its_harness_view() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);
    h.app.wait_for("id:mode-picker-btn").unwrap();
    h.app.wait_until("the app follows the event stream", Duration::from_secs(3), |_| h.state.lock().unwrap().events.receiver_count() > 0).unwrap();
    assert!(h.state.lock().unwrap().events_harness.iter().all(|asked| *asked), "the stream asks for harness_changed");

    h.app.press("id:mode-picker-btn").unwrap();
    h.app.wait_press("id:mode-option-auto");
    h.app.wait_for("builtin can't run Auto, so turns here run at Approval required.").unwrap();
    {
        let s = h.state.lock().unwrap();
        assert_eq!(serde_json::to_value(&s.harness_updates).unwrap(), json!([{ "runtime_mode": "auto" }]));
        assert_eq!(s.candidate_selections.last().unwrap().runtime_mode, Some(RuntimeMode::Auto));
    }

    // Changed elsewhere (`miumiu session mode … full-access --plan`): the view the stream pushes shows it.
    {
        let mut s = h.state.lock().unwrap();
        s.session_harness = SessionHarness { preference: None, runtime_mode: Some(RuntimeMode::FullAccess), interaction_mode: Some(InteractionMode::Plan) };
        let view = s.harness_view();
        s.push_event(1, json!({ "event": "harness_changed", "value": view }));
    }
    h.app.wait_for("Plan · Full access").unwrap();
    h.app.wait_for_gone("id:composer-mode-notice", Duration::from_secs(3)).unwrap();
    assert_eq!(h.state.lock().unwrap().candidate_selections.last().unwrap().runtime_mode, Some(RuntimeMode::FullAccess));
}

#[test]
fn a_turn_waiting_for_reconciliation_is_reconciled_through_the_native_client() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);
    h.app.wait_for("id:mode-picker-btn").unwrap();
    h.app.wait_until("the app follows the event stream", Duration::from_secs(3), |_| h.state.lock().unwrap().events.receiver_count() > 0).unwrap();
    assert!(!h.app.screen().matches("id:reconcile-card").unwrap());

    // A restart left a turn's write in doubt, and the owner's next message was refused for it:
    // the stream pushes the session's view.
    let key = AttemptKey { run_id: "run-doubt".into(), attempt_id: "a-1".into(), fence: 3 };
    {
        let mut s = h.state.lock().unwrap();
        s.awaiting_reconciliation = Some(key.clone());
        let view = s.harness_view();
        s.push_event(1, json!({ "event": "harness_changed", "value": view }));
    }
    h.app.wait_for("id:reconcile-card").unwrap();
    h.app.type_text("id:reconcile-evidence-input", "The deploy log shows it never ran").unwrap();
    h.app.press("id:reconcile-cancelled").unwrap();
    h.app.wait_for_gone("id:reconcile-card", Duration::from_secs(3)).unwrap();
    let reconciled = h.state.lock().unwrap().reconciliations.clone();
    assert_eq!(
        reconciled,
        [ReconcileRequest { key, outcome: ReconcileOutcome::Cancelled, evidence: "The deploy log shows it never ran".into() }]
    );
}

#[test]
fn a_held_reply_and_the_messages_queued_behind_it_are_handled_through_the_native_client() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let key = AttemptKey { run_id: "run-held".into(), attempt_id: "a-1".into(), fence: 2 };
    let held = key.clone();
    let mut h = spawn_configured_test_app(false, false, move |s| s.awaiting_projection = Some(held));
    h.app.wait_for("id:projection-card").unwrap();
    h.app.wait_until("the app follows the event stream", Duration::from_secs(3), |_| h.state.lock().unwrap().events.receiver_count() > 0).unwrap();

    // A message sent behind the held reply says what it waits for; stopping it withdraws it and
    // puts its text back after the draft written meanwhile, with no error.
    const SENT: &str = "Then look behind the held reply";
    h.app.wait_type("id:composer-input", SENT);
    h.app.press("id:send-btn").unwrap();
    h.app.wait_for("Waiting for the previous reply to be saved").unwrap();
    assert!(!h.app.screen().matches("id:queued-input").unwrap(), "the message this window streams shows no queued row");
    h.app.type_text("id:composer-input", "A new thought").unwrap();
    h.app.press("id:host-stop-btn").unwrap();
    let both = format!("A new thought\n\n{SENT}");
    h.app.wait_until("the withdrawn text is back after the draft", Duration::from_secs(5), |s| s.input_text("id:composer-input").ok().flatten() == Some(both.as_str())).unwrap();
    assert!(!h.app.screen().shows("cancelled before queued input started"));
    h.app.clear("id:composer-input").unwrap();

    // A message queued before the app opened shows as a row; withdrawing it brings its text back.
    {
        let mut s = h.state.lock().unwrap();
        s.queued.push(("msg-earlier".into(), "What about the second file?".into()));
        let view = s.harness_view();
        s.push_event(91, json!({ "event": "harness_changed", "value": view }));
    }
    h.app.wait_for("id:queued-input").unwrap();
    h.app.press("id:queued-input-withdraw").unwrap();
    h.app.wait_for_gone("id:queued-input", Duration::from_secs(3)).unwrap();
    h.app.wait_until("the queued text is back", Duration::from_secs(3), |s| s.input_text("id:composer-input").ok().flatten() == Some("What about the second file?")).unwrap();
    h.app.clear("id:composer-input").unwrap();

    // An edit sent behind the held reply truncates the conversation from the edited turn, then
    // waits; stopping it puts its text in the composer, since the edited turn is gone.
    h.app.wait_type("id:composer-input", "Plan the first morning");
    h.app.press("id:send-btn").unwrap();
    h.app.wait_for("id:edit-turn-run-1").unwrap();
    h.app.press("id:edit-turn-run-1").unwrap();
    h.app.wait_for("id:edit-turn-input").unwrap();
    h.app.clear("id:edit-turn-input").unwrap();
    const EDITED: &str = "Redo the morning behind the held reply";
    h.app.type_text("id:edit-turn-input", EDITED).unwrap();
    h.app.press("id:edit-resubmit-btn").unwrap();
    h.app.wait_for("Waiting for the previous reply to be saved").unwrap();
    h.app.press("id:stop-btn").unwrap();
    h.app.wait_until("the edited text is in the composer", Duration::from_secs(5), |s| s.input_text("id:composer-input").ok().flatten() == Some(EDITED)).unwrap();
    assert!(!h.app.screen().matches("id:edit-turn-input").unwrap(), "the edited turn is gone, and its editor with it");
    assert!(h.state.lock().unwrap().truncate_calls.contains(&("sess-default".into(), "run-1".into())));

    // "Stop waiting" posts the held reply's key, and the card goes.
    h.app.press("id:projection-abandon").unwrap();
    h.app.wait_for_gone("id:projection-card", Duration::from_secs(3)).unwrap();
    let s = h.state.lock().unwrap();
    assert_eq!(s.projection_actions, [("abandon", key)]);
    assert_eq!(s.withdrawals, ["msg-earlier".to_owned()]);
}

#[test]
fn a_second_stop_press_keeps_a_withdrawn_message() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let held = AttemptKey { run_id: "run-held".into(), attempt_id: "a-1".into(), fence: 2 };
    let mut h = spawn_configured_test_app(false, false, move |s| {
        s.awaiting_projection = Some(held);
        s.held_stream_ends_late = true;
    });
    h.app.wait_for("id:projection-card").unwrap();
    h.app.wait_until("the app follows the event stream", Duration::from_secs(3), |_| h.state.lock().unwrap().events.receiver_count() > 0).unwrap();

    // The first press withdraws the queued message; the second lands before its stream's end
    // reaches the app, and the daemon answers it "idle". The message still comes back, with no error.
    const SENT: &str = "Then look behind the held reply";
    h.app.wait_type("id:composer-input", SENT);
    h.app.press("id:send-btn").unwrap();
    h.app.wait_for("Waiting for the previous reply to be saved").unwrap();
    h.app.press("id:stop-btn").unwrap();
    h.app.wait_until("the daemon withdrew the message", Duration::from_secs(3), |_| h.state.lock().unwrap().cancels.len() == 1).unwrap();
    h.app.press("id:stop-btn").unwrap();
    h.app.wait_until("the withdrawn text is back", Duration::from_secs(5), |s| s.input_text("id:composer-input").ok().flatten() == Some(SENT)).unwrap();
    assert!(!h.app.screen().shows("cancelled before queued input started"));
    assert_eq!(h.state.lock().unwrap().cancels, ["withdrawn", "idle"]);
}

#[test]
fn remote_layout_events_hide_the_sidebar_and_edits_use_the_new_revision() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(false, false);
    h.app.wait_for("id:sidebar-collapse-btn").unwrap();
    h.app.wait_until("subscribed", Duration::from_secs(3), |_| {
        h.state.lock().unwrap().events.receiver_count() > 0
    }).unwrap();
    {
        let mut s = h.state.lock().unwrap();
        s.layout = Some(json!({
            "format": "miumiu.desktop.layout.v1", "revision": 2,
            "value": { "dock": { "center": { "type": "tabs", "panels": ["chat"] } } }
        }));
        s.push_event(1, json!({ "event": "desktop_layout_changed", "value": { "revision": 2 } }));
    }
    h.app.wait_press("id:sidebar-expand-btn");
    // The write has no visual result. Pump the debounce timer and check the daemon directly.
    for _ in 0..30 {
        h.app.wait(Duration::from_millis(100)).unwrap();
        if h.state.lock().unwrap().layout.as_ref().unwrap()["revision"] == 3 {
            break;
        }
    }
    let s = h.state.lock().unwrap();
    let record = s.layout.as_ref().unwrap();
    assert_eq!(record["revision"], 3);
    assert_eq!(record["value"]["dock"]["left"]["open"], true);
}
