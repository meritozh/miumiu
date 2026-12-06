#![cfg(all(feature = "desktop", target_os = "macos"))]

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
use miumiu_contracts::daemon::{DAEMON_API_VERSION_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER};
use miumiu_native::{DaemonConnection, DaemonHost, SetupProviderOption};
use nsh_core::geometry::{Edges, Points, size};
use nsh_core::platform::{Environment, Idiom, Os};
use nsh_engine::{Bundle, EngineConfig};
use nsh_testing::Headless;
use serde_json::{Value, json};
use tempfile::TempDir;

static TEST_SERIAL: Mutex<()> = Mutex::new(());

// Minimal valid 1x1 transparent PNG.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

struct MockDaemonState {
    needs_setup: bool,
    appearance: String,
    workspace_root: String,
    data_root: String,
    projects: Vec<Value>,
    sessions: Vec<Value>,
    turns_by_session: HashMap<String, Vec<Value>>,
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
}

impl MockDaemonState {
    fn new_with_mode(
        workspace_root: String,
        data_root: String,
        needs_setup: bool,
        unconfigured: bool,
    ) -> Self {
        let mut turns_by_session = HashMap::new();
        turns_by_session.insert("sess-default".to_string(), vec![]);
        Self {
            needs_setup,
            appearance: "system".to_string(),
            workspace_root,
            data_root,
            projects: vec![],
            sessions: vec![json!({
                "session_id": "sess-default",
                "title": "Welcome chat",
                "preview": "",
                "source": "chat",
                "status": "idle",
                "turn_count": 0,
                "created_at_ts": 1000,
                "updated_at_ts": 1000,
                "project_id": null,
            })],
            turns_by_session,
            chat_route: if unconfigured {
                Value::Null
            } else {
                json!({
                    "provider": "moonshot",
                    "model": "kimi-k3",
                    "reasoningEffort": "high",
                })
            },
            models: vec![
                json!({
                    "info": {
                        "id": "kimi-k3",
                        "provider": "moonshot",
                        "name": "Kimi K3",
                        "limit": { "context": 128000, "output": 16384 },
                        "capabilities": {
                            "tools": true,
                            "reasoning": true,
                            "attachment": true,
                            "modalities": { "input": ["text", "image"], "output": ["text"] }
                        }
                    },
                    "source": "catalog",
                    "selectable": !unconfigured,
                }),
                json!({
                    "info": {
                        "id": "gpt-4o-mini",
                        "provider": "openai",
                        "name": "GPT-4o mini",
                        "limit": { "context": 128000, "output": 16384 },
                        "capabilities": {
                            "tools": true,
                            "reasoning": false,
                            "attachment": true,
                            "modalities": { "input": ["text", "image"], "output": ["text"] }
                        }
                    },
                    "source": "catalog",
                    "selectable": !unconfigured,
                }),
            ],
            providers_settings: vec![
                json!({
                    "id": "moonshot",
                    "label": "Moonshot",
                    "usesSubscription": false,
                    "defaultBaseUrl": "https://api.moonshot.cn/v1",
                    "defaultModel": "kimi-k3",
                    "baseUrl": if unconfigured { Value::Null } else { json!("https://api.moonshot.cn/v1") },
                    "hasApiKey": !unconfigured,
                    "apiKeyMasked": if unconfigured { Value::Null } else { json!("sk-****k3") },
                    "enabled": true,
                    "authenticated": !unconfigured,
                    "keySource": if unconfigured { "None" } else { "Config" },
                }),
                json!({
                    "id": "openai",
                    "label": "OpenAI",
                    "usesSubscription": false,
                    "defaultBaseUrl": "https://api.openai.com/v1",
                    "defaultModel": "gpt-4o-mini",
                    "baseUrl": if unconfigured { Value::Null } else { json!("https://api.openai.com/v1") },
                    "hasApiKey": !unconfigured,
                    "apiKeyMasked": if unconfigured { Value::Null } else { json!("sk-****oai") },
                    "enabled": true,
                    "authenticated": !unconfigured,
                    "keySource": if unconfigured { "None" } else { "Config" },
                }),
            ],
            route_updates: vec![],
            truncate_calls: vec![],
            fork_calls: vec![],
            settings_updates: vec![],
            project_seq: 0,
            session_seq: 0,
            run_seq: 0,
        }
    }

    fn settings_snapshot(&self) -> Value {
        json!({
            "appearance": self.appearance,
            "workspaceRoot": self.workspace_root,
            "chatRoute": self.chat_route,
            "providers": self.providers_settings,
            "dataRoot": self.data_root,
        })
    }
}

async fn bootstrap_handler(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Json<Value> {
    let s = state.lock().unwrap();
    let providers: Vec<Value> = s
        .providers_settings
        .iter()
        .map(|p| {
            let pid = p["id"].as_str().unwrap_or("");
            let model_count = s
                .models
                .iter()
                .filter(|m| m["info"]["provider"] == pid)
                .count();
            json!({
                "id": pid,
                "keySource": p["keySource"],
                "enabled": p["enabled"],
                "authenticated": p["authenticated"],
                "modelCount": model_count,
            })
        })
        .collect();
    Json(json!({
        "apiVersion": 2,
        "processId": std::process::id(),
        "bundleName": "standard",
        "compiledFeatures": ["bundle-standard"],
        "dataRoot": s.data_root,
        "workspaceRoot": s.workspace_root,
        "defaultSessionId": "sess-default",
        "featureSnapshot": {
            "activeBundle": "standard",
            "modules": [],
        },
        "tools": [],
        "projects": s.projects,
        "sessions": s.sessions,
        "tasks": [],
        "subAgents": [],
        "providers": providers,
        "models": s.models,
        "chatRoute": s.chat_route,
        "metrics": { "totalTurns": 0, "totalToolCalls": 0, "totalTokens": 0 },
        "mcp": [],
        "skills": [],
        "workflows": [],
        "rhaiWorkflows": [],
    }))
}

async fn get_settings_handler(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Json<Value> {
    Json(state.lock().unwrap().settings_snapshot())
}

async fn update_settings_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    Json(req): Json<Value>,
) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.settings_updates.push(req.clone());
    if let Some(app) = req.get("appearance").and_then(Value::as_str) {
        s.appearance = app.to_string();
    }
    let workspace_changed = req
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .is_some_and(|ws| ws != s.workspace_root);
    if let Some(ws) = req.get("workspaceRoot").and_then(Value::as_str) {
        s.workspace_root = ws.to_string();
    }
    let mut first_authenticated: Option<(String, String)> = None;
    if let Some(patches) = req.get("providers").and_then(Value::as_object) {
        for (pid, patch) in patches {
            if let Some(entry) = s.providers_settings.iter_mut().find(|p| p["id"] == pid.as_str()) {
                let default_model = entry["defaultModel"].as_str().unwrap_or("").to_string();
                if let Some(key) = patch
                    .get("apiKey")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                {
                    let suffix: String = key
                        .chars()
                        .rev()
                        .take(4)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    entry["hasApiKey"] = json!(true);
                    entry["authenticated"] = json!(true);
                    entry["apiKeyMasked"] = json!(format!("••••{suffix}"));
                    entry["keySource"] = json!("Config");
                }
                if let Some(url) = patch.get("baseUrl") {
                    entry["baseUrl"] = url.clone();
                }
                if entry["authenticated"] == json!(true) && first_authenticated.is_none() {
                    first_authenticated = Some((pid.clone(), default_model));
                }
            }
            for model in &mut s.models {
                if model["info"]["provider"] == pid.as_str() {
                    model["selectable"] = json!(true);
                }
            }
        }
    }
    if let Some(route) = req.get("chatRoute").filter(|v| v.is_object()) {
        s.chat_route = route.clone();
    } else if s.chat_route.is_null() {
        if let Some((provider, model)) = first_authenticated {
            s.chat_route = json!({
                "provider": provider,
                "model": model,
            });
        }
    }
    let snap = s.settings_snapshot();
    Json(json!({
        "saved": true,
        "restartRequired": workspace_changed,
        "settings": snap,
    }))
}

async fn verify_daemon_headers(req: Request, next: Next) -> Result<Response, StatusCode> {
    let cap = req
        .headers()
        .get(MEMORY_OPERATOR_CAPABILITY_HEADER)
        .and_then(|v| v.to_str().ok());
    let ver = req
        .headers()
        .get(DAEMON_API_VERSION_HEADER)
        .and_then(|v| v.to_str().ok());
    if cap != Some("test-cap") || ver != Some("2") {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(req).await)
}

async fn list_projects_handler(State(state): State<Arc<Mutex<MockDaemonState>>>) -> Json<Value> {
    Json(json!({ "projects": state.lock().unwrap().projects.clone() }))
}

async fn create_project_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    Json(req): Json<Value>,
) -> Response {
    let mut s = state.lock().unwrap();
    s.project_seq += 1;
    let id = format!("proj-{}", s.project_seq);
    let ts = 2000 + s.project_seq;
    let proj = json!({
        "id": id,
        "name": req.get("name").and_then(Value::as_str).unwrap_or("Untitled"),
        "workspaceRoot": req.get("workspaceRoot").cloned().unwrap_or(Value::Null),
        "instructions": req.get("instructions").cloned().unwrap_or(Value::Null),
        "createdAtTs": ts,
        "updatedAtTs": ts,
    });
    s.projects.push(proj.clone());
    (StatusCode::CREATED, Json(proj)).into_response()
}

async fn update_project_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath(project_id): AxumPath<String>,
    Json(req): Json<Value>,
) -> Response {
    let mut s = state.lock().unwrap();
    let Some(proj) = s.projects.iter_mut().find(|p| p["id"] == project_id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "unknown project" }))).into_response();
    };
    if let Some(name) = req.get("name").and_then(Value::as_str) {
        proj["name"] = Value::String(name.to_string());
    }
    if let Some(ws) = req.get("workspaceRoot") {
        proj["workspaceRoot"] = ws.clone();
    }
    if let Some(inst) = req.get("instructions") {
        proj["instructions"] = inst.clone();
    }
    Json(proj.clone()).into_response()
}

async fn delete_project_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath(project_id): AxumPath<String>,
) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.projects.retain(|p| p["id"] != project_id);
    for sess in &mut s.sessions {
        if sess["project_id"] == project_id {
            sess["project_id"] = Value::Null;
        }
    }
    Json(json!({ "ok": true }))
}

async fn chat_new_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    Json(req): Json<Value>,
) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.session_seq += 1;
    let id = format!("sess-{}", s.session_seq);
    let ts = 3000 + s.session_seq;
    let title = req
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("New Chat");
    let project_id = req.get("projectId").cloned().unwrap_or(Value::Null);
    let summary = json!({
        "session_id": id,
        "title": title,
        "preview": "",
        "source": "chat",
        "status": "idle",
        "turn_count": 0,
        "created_at_ts": ts,
        "updated_at_ts": ts,
        "project_id": project_id,
    });
    s.sessions.push(summary.clone());
    s.turns_by_session.insert(id.clone(), vec![]);
    Json(json!({ "ok": true, "sessionId": id, "session": summary }))
}

async fn load_session_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath(session_id): AxumPath<String>,
) -> Json<Value> {
    let s = state.lock().unwrap();
    let turns = s
        .turns_by_session
        .get(&session_id)
        .cloned()
        .unwrap_or_default();
    Json(json!({
        "sessionId": session_id,
        "conversations": turns,
        "tools": [],
        "nextCursor": null,
    }))
}

async fn update_session_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath(session_id): AxumPath<String>,
    Json(req): Json<Value>,
) -> Response {
    let mut s = state.lock().unwrap();
    let Some(sess) = s
        .sessions
        .iter_mut()
        .find(|x| x["session_id"] == session_id)
    else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "unknown session" }))).into_response();
    };
    if let Some(title) = req.get("title") {
        sess["title"] = title.clone();
    }
    if let Some(pid) = req.get("projectId") {
        sess["project_id"] = pid.clone();
    }
    Json(sess.clone()).into_response()
}

async fn delete_session_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath(session_id): AxumPath<String>,
) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.sessions.retain(|x| x["session_id"] != session_id);
    s.turns_by_session.remove(&session_id);
    Json(json!({ "ok": true }))
}

async fn session_history_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath(session_id): AxumPath<String>,
    Json(req): Json<Value>,
) -> Json<Value> {
    let mut s = state.lock().unwrap();
    let mut removed = 0;
    if req.get("operation").and_then(Value::as_str) == Some("truncate_from") {
        let run_id = req.get("runId").and_then(Value::as_str).unwrap_or("");
        s.truncate_calls.push((session_id.clone(), run_id.to_string()));
        if let Some(turns) = s.turns_by_session.get_mut(&session_id) {
            if let Some(pos) = turns.iter().position(|t| t["runId"] == run_id) {
                removed = turns.len() - pos;
                turns.truncate(pos);
            }
        }
    }
    Json(json!({
        "input": null,
        "removedMessages": removed,
        "compactionRequested": false,
    }))
}

async fn fork_session_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    AxumPath(session_id): AxumPath<String>,
    Json(req): Json<Value>,
) -> Response {
    let mut s = state.lock().unwrap();
    s.session_seq += 1;
    let up_to = req
        .get("upToRunId")
        .and_then(Value::as_str)
        .map(str::to_string);
    s.fork_calls.push((session_id.clone(), up_to.clone()));
    let new_id = format!("sess-fork-{}", s.session_seq);
    let mut cloned_turns = s
        .turns_by_session
        .get(&session_id)
        .cloned()
        .unwrap_or_default();
    if let Some(target_run) = up_to {
        if let Some(pos) = cloned_turns.iter().position(|t| t["runId"] == target_run) {
            cloned_turns.truncate(pos + 1);
        }
    }
    for turn in &mut cloned_turns {
        turn["sessionId"] = Value::String(new_id.clone());
    }
    let parent_proj = s
        .sessions
        .iter()
        .find(|x| x["session_id"] == session_id)
        .and_then(|x| x.get("project_id").cloned())
        .unwrap_or(Value::Null);
    let summary = json!({
        "session_id": new_id,
        "title": "Forked Paris trip",
        "preview": "Forked turn",
        "source": "chat",
        "status": "idle",
        "turn_count": cloned_turns.len(),
        "created_at_ts": 4000 + s.session_seq,
        "updated_at_ts": 4000 + s.session_seq,
        "project_id": parent_proj,
    });
    s.turns_by_session.insert(new_id, cloned_turns);
    s.sessions.push(summary.clone());
    (StatusCode::CREATED, Json(summary)).into_response()
}

async fn set_chat_route_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    Json(req): Json<Value>,
) -> Json<Value> {
    let mut s = state.lock().unwrap();
    s.route_updates.push(req.clone());
    let mut route = json!({
        "provider": req["provider"],
        "model": req["model"],
    });
    if let Some(effort) = req.get("reasoningEffort").filter(|v| !v.is_null()) {
        route["reasoningEffort"] = effort.clone();
    }
    s.chat_route = route.clone();
    Json(json!({ "ok": true, "route": route }))
}

async fn workspace_files_handler(
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    let q = query
        .get("query")
        .map(|v| v.to_lowercase())
        .unwrap_or_default();
    let mut files = vec![
        "A week in Paris.pdf".to_string(),
        "paris_map.png".to_string(),
        "notes.md".to_string(),
    ];
    if !q.is_empty() {
        files.retain(|f| f.to_lowercase().contains(&q));
    }
    Json(json!({ "files": files }))
}

async fn chat_handler(
    State(state): State<Arc<Mutex<MockDaemonState>>>,
    Json(req): Json<Value>,
) -> Response {
    let session_id = req["sessionId"].as_str().unwrap_or("sess-default").to_string();
    assert!(
        req.get("text").is_none(),
        "POST /chat payload must translate text to message without keeping text: {req}"
    );
    let prompt = req["message"].as_str().unwrap_or("").to_string();
    assert!(!prompt.is_empty(), "POST /chat missing message text: {req}");
    let attachments = req
        .get("attachments")
        .cloned()
        .unwrap_or_else(|| Value::Array(vec![]));

    let (run_id, reply_text) = {
        let mut s = state.lock().unwrap();
        s.run_seq += 1;
        let run_id = format!("run-{}", s.run_seq);
        let ws = Path::new(&s.workspace_root);
        let pdf_path = ws.join("A week in Paris.pdf");
        let png_path = ws.join("paris_map.png");
        let outside_dir = ws.parent().unwrap().join("outside");
        let outside_png = outside_dir.join("secret_leak.png");
        let outside_txt = outside_dir.join("secret_note.txt");
        let reply = format!(
            "Response for \"{prompt}\": Open `{}` and inspect `{}` (ignore ![secret]({}) and [secret]({})).",
            pdf_path.display(),
            png_path.display(),
            outside_png.display(),
            outside_txt.display(),
        );
        let turn = json!({
            "schemaVersion": 1,
            "sessionId": session_id,
            "runId": run_id,
            "runKind": "chat",
            "status": "completed",
            "disposition": "visible",
            "startedAtTs": 1000,
            "completedAtTs": 10000,
            "elapsedMs": 9000,
            "error": null,
            "items": [
                {
                    "itemId": format!("{run_id}-user"),
                    "sequence": 1,
                    "revision": 1,
                    "status": "completed",
                    "startedAtTs": 1000,
                    "completedAtTs": 1000,
                    "content": {
                        "type": "user_message",
                        "text": prompt,
                        "attachments": attachments,
                    }
                },
                {
                    "itemId": format!("{run_id}-reason"),
                    "sequence": 2,
                    "revision": 1,
                    "status": "completed",
                    "startedAtTs": 1000,
                    "completedAtTs": 4000,
                    "content": {
                        "type": "reasoning",
                        "text": "Planned landmarks, cafes, and Seine stroll.",
                    }
                },
                {
                    "itemId": format!("{run_id}-tool"),
                    "sequence": 3,
                    "revision": 1,
                    "status": "completed",
                    "startedAtTs": 4000,
                    "completedAtTs": 8000,
                    "content": {
                        "type": "tool_call",
                        "tool_call_id": format!("{run_id}-tc1"),
                        "tool_name": "export_itinerary",
                        "category": "change",
                        "summary": "Generated PDF itinerary and illustrated map",
                    }
                },
                {
                    "itemId": format!("{run_id}-assistant"),
                    "sequence": 4,
                    "revision": 1,
                    "status": "completed",
                    "startedAtTs": 8000,
                    "completedAtTs": 10000,
                    "content": {
                        "type": "assistant_message",
                        "text": reply,
                    }
                }
            ]
        });
        s.turns_by_session.entry(session_id.clone()).or_default().push(turn);
        (run_id, reply)
    };

    let events: Vec<Result<Event, std::convert::Infallible>> = vec![
        Ok(Event::default()
            .event("turn_start")
            .data(json!({ "runId": run_id }).to_string())),
        Ok(Event::default()
            .event("reasoning")
            .data("Planned landmarks, cafes, and Seine stroll.")),
        Ok(Event::default().event("text_delta").data(reply_text)),
        Ok(Event::default().event("done").data("[DONE]")),
    ];
    let body = Sse::new(stream::iter(events)).keep_alive(KeepAlive::default());
    let mut resp = body.into_response();
    resp.headers_mut().insert(
        "x-miumiu-request-id",
        axum::http::HeaderValue::from_str(&format!("req-{run_id}")).unwrap(),
    );
    resp
}

async fn events_handler() -> Sse<impl futures::Stream<Item = Result<Event, std::convert::Infallible>>> {
    Sse::new(stream::pending()).keep_alive(KeepAlive::default())
}

struct TestHost {
    conn: DaemonConnection,
    state: Arc<Mutex<MockDaemonState>>,
}

impl DaemonHost for TestHost {
    fn data_root(&self) -> String {
        self.conn.data_root.clone()
    }
    fn config_needs_setup(&self) -> bool {
        self.state.lock().unwrap().needs_setup
    }
    fn setup_providers(&self) -> Vec<SetupProviderOption> {
        vec![SetupProviderOption {
            id: "openai".into(),
            label: "OpenAI".into(),
            uses_subscription: false,
            default_base_url: "https://api.openai.com/v1".into(),
            default_model: "gpt-4o".into(),
        }]
    }
    fn ensure_daemon(&self) -> anyhow::Result<DaemonConnection> {
        Ok(self.conn.clone())
    }
    fn submit_setup(&self, _payload: Value) -> anyhow::Result<Value> {
        self.state.lock().unwrap().needs_setup = false;
        Ok(json!({ "saved": true, "restartRequired": false }))
    }
    fn skip_setup(&self) -> anyhow::Result<Value> {
        self.state.lock().unwrap().needs_setup = false;
        Ok(json!({ "saved": true, "restartRequired": false }))
    }
    fn initial_appearance(&self) -> String {
        self.state.lock().unwrap().appearance.clone()
    }
}

struct TestHarness {
    _temp: TempDir,
    _rt: tokio::runtime::Runtime,
    state: Arc<Mutex<MockDaemonState>>,
    app: Headless,
}

fn compiled_desktop_bundle() -> &'static Bundle {
    static BUNDLE: OnceLock<Bundle> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("desktop/App.tsx");
        let ui_sets = vec![nsh_base::registry(), miumiu_native::registry()];
        nsh_testing::compile_tsx(&entry, &ui_sets).expect("compile desktop/App.tsx bundle")
    })
}

fn spawn_test_app(needs_setup: bool) -> TestHarness {
    spawn_test_app_with(needs_setup, false)
}

fn spawn_test_app_with(needs_setup: bool, unconfigured: bool) -> TestHarness {
    let temp = tempfile::tempdir().expect("tempdir");
    let ws = temp.path().join("workspace");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws.join("A week in Paris.pdf"), b"%PDF-1.4\n").unwrap();
    std::fs::write(ws.join("paris_map.png"), TINY_PNG).unwrap();
    std::fs::write(ws.join("notes.md"), "# Paris notes\n").unwrap();
    std::fs::write(outside.join("secret_leak.png"), TINY_PNG).unwrap();
    std::fs::write(outside.join("secret_note.txt"), b"top secret\n").unwrap();

    let state = Arc::new(Mutex::new(MockDaemonState::new_with_mode(
        ws.to_string_lossy().into_owned(),
        temp.path().to_string_lossy().into_owned(),
        needs_setup,
        unconfigured,
    )));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let router = Router::new()
        .route("/v1/bootstrap", get(bootstrap_handler))
        .route(
            "/v1/settings",
            get(get_settings_handler).post(update_settings_handler),
        )
        .route(
            "/v1/projects",
            get(list_projects_handler).post(create_project_handler),
        )
        .route(
            "/v1/projects/{project_id}",
            patch(update_project_handler).delete(delete_project_handler),
        )
        .route("/chat/new", post(chat_new_handler))
        .route("/chat", post(chat_handler))
        .route(
            "/v1/sessions/{session_id}",
            get(load_session_handler)
                .patch(update_session_handler)
                .delete(delete_session_handler),
        )
        .route("/v1/sessions/{session_id}/history", post(session_history_handler))
        .route("/v1/sessions/{session_id}/fork", post(fork_session_handler))
        .route("/v1/models/chat-route", post(set_chat_route_handler))
        .route("/v1/workspace/files", get(workspace_files_handler))
        .route("/v1/events", get(events_handler))
        .layer(middleware::from_fn(verify_daemon_headers))
        .with_state(state.clone());

    let addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        addr
    });

    let conn = DaemonConnection {
        base_url: format!("http://{addr}"),
        auth_token: None,
        memory_operator_capability: "test-cap".into(),
        data_root: temp.path().to_string_lossy().into_owned(),
    };
    miumiu_native::install_host(Arc::new(TestHost {
        conn,
        state: state.clone(),
    }));

    let mut env = Environment::default();
    env.os = Os::MacOs;
    env.idiom = Idiom::Desktop;
    env.file_requests = true;
    env.window = size(Points(1280.0), Points(800.0));
    env.title_bar = Edges {
        top: Points(44.0),
        right: Points(0.0),
        bottom: Points(0.0),
        left: Points(78.0),
    };

    let config = EngineConfig {
        viewport: size(Points(1280.0), Points(800.0)),
        environment: env,
        ui_sets: vec![nsh_base::registry(), miumiu_native::registry()],
        ..EngineConfig::new(compiled_desktop_bundle().clone())
    };
    let app = Headless::start(config).expect("start headless NSH engine");
    TestHarness {
        _temp: temp,
        _rt: rt,
        state,
        app,
    }
}

#[test]
fn onboarding_submits_setup_and_enters_main_workspace() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app(true);

    h.app.wait_for("Welcome to MiuMiu").unwrap();
    h.app
        .type_text("id:onboarding-apikey-input", "sk-test-123")
        .unwrap();
    h.app.press("id:onboarding-submit-btn").unwrap();

    h.app.wait_for("New Project").unwrap();
    assert!(h.app.screen().shows("Welcome chat"));
    assert!(!h.state.lock().unwrap().needs_setup);
}

#[test]
fn projects_chats_model_reasoning_effort_and_no_voice_ui() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app(false);

    h.app.wait_for("New Project").unwrap();

    // Ensure no voice/microphone controls appear anywhere on screen.
    for text in h.app.screen().texts() {
        let lower = text.to_lowercase();
        assert!(
            !lower.contains("dictate") && !lower.contains("microphone"),
            "unexpected voice UI text: {text}"
        );
    }

    // Create "Paris trip" project via modal.
    h.app.press("id:new-project-btn").unwrap();
    h.app.wait_for("id:project-name-input").unwrap();
    h.app
        .type_text("id:project-name-input", "Paris trip")
        .unwrap();
    h.app.press("id:project-save-btn").unwrap();
    h.app.wait_for("Paris trip").unwrap();

    // Create a chat inside "Paris trip" and check active bottom-right project caption.
    let project_id = h.state.lock().unwrap().projects[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    h.app
        .press(&format!("id:project-new-chat-{project_id}"))
        .unwrap();
    h.app.wait_for("id:active-project-caption").unwrap();
    assert_eq!(
        h.app
            .screen()
            .matches("id:active-project-caption")
            .unwrap(),
        true
    );

    // Model + ReasoningEffort pill starts at Kimi K3 + High; switch effort to Max.
    h.app.wait_for("Kimi K3").unwrap();
    h.app.wait_for("High").unwrap();
    h.app.press("id:model-picker-btn").unwrap();
    h.app.wait_for("id:effort-max").unwrap();
    h.app.press("id:effort-max").unwrap();
    h.app.wait_for("Max").unwrap();

    // Switch to non-reasoning model -> effort picker disappears.
    h.app.press("id:model-option-gpt-4o-mini").unwrap();
    h.app.wait_for("GPT-4o mini").unwrap();
    h.app
        .wait_for_gone("id:composer-effort-label", Duration::from_secs(3))
        .unwrap();

    let updates = h.state.lock().unwrap().route_updates.clone();
    assert!(updates.iter().any(|u| {
        u["provider"] == "moonshot" && u["model"] == "kimi-k3" && u["reasoningEffort"] == "max"
    }));
    assert!(updates.iter().any(|u| {
        u["provider"] == "openai"
            && u["model"] == "gpt-4o-mini"
            && u.get("reasoningEffort").is_none()
    }));
}

#[test]
fn chat_streaming_worked_toggle_artifacts_copy_edit_and_fork() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app(false);

    h.app.wait_for("id:composer-input").unwrap();
    h.app
        .type_text(
            "id:composer-input",
            "Turn my saved places into a relaxed Paris trip",
        )
        .unwrap();
    h.app.press("id:send-btn").unwrap();

    // Wait for persisted enriched turn with Worked for 9s and artifact chips.
    h.app.wait_for("Worked for 9s").unwrap();
    h.app.wait_for("A week in Paris.pdf").unwrap();
    h.app.wait_for("id:artifact-image-run-1-0").unwrap();
    assert!(!h.app.screen().matches("id:artifact-image-run-1-1").unwrap());
    assert!(!h.app.screen().matches("id:artifact-file-run-1-1").unwrap());
    assert!(!h.app.screen().shows("secret_leak.png"));
    assert!(!h.app.screen().shows("secret_note.txt"));

    // Expand "Worked for 9s" to reveal reasoning + tool call details.
    h.app.press("id:worked-toggle-run-1").unwrap();
    h.app
        .wait_for("Planned landmarks, cafes, and Seine stroll.")
        .unwrap();
    assert!(h.app.screen().shows("export_itinerary"));

    // Click artifact chip -> triggers platform open_path request.
    h.app.press("id:artifact-file-run-1-0").unwrap();
    h.app
        .wait_until("file open request recorded", Duration::from_secs(3), |s| {
            !s.file_requests().is_empty()
        })
        .unwrap();

    // Copy assistant response -> copies to NSH clipboard.
    h.app.press("id:copy-assistant-run-1").unwrap();
    h.app
        .wait_until("clipboard populated", Duration::from_secs(3), |s| {
            s.clipboard()
                .is_some_and(|c| c.contains("Response for \"Turn my saved places"))
        })
        .unwrap();

    // Edit & Resubmit user message -> calls TruncateFrom(run-1) and streams run-2.
    h.app.press("id:edit-turn-run-1").unwrap();
    h.app.wait_for("id:edit-turn-input").unwrap();
    h.app.clear("id:edit-turn-input").unwrap();
    h.app
        .type_text("id:edit-turn-input", "Focus on art museums instead")
        .unwrap();
    h.app.press("id:edit-resubmit-btn").unwrap();
    h.app
        .wait_for("Focus on art museums instead")
        .unwrap();
    assert!(
        h.state
            .lock()
            .unwrap()
            .truncate_calls
            .contains(&("sess-default".to_string(), "run-1".to_string()))
    );

    // Fork conversation from run-2 -> switches active session to Forked Paris trip.
    h.app.press("id:fork-turn-run-2").unwrap();
    h.app.wait_for("Forked Paris trip").unwrap();
    assert!(
        h.state
            .lock()
            .unwrap()
            .fork_calls
            .contains(&("sess-default".to_string(), Some("run-2".to_string())))
    );
}

#[test]
fn inspector_drawer_collapsed_by_default_and_dual_theme_settings_persist() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app(false);

    h.app.wait_for("id:inspector-toggle-btn").unwrap();
    assert!(!h.app.screen().matches("id:inspector-drawer").unwrap());

    // Toggle right Inspector drawer open and filter workspace files.
    h.app.press("id:inspector-toggle-btn").unwrap();
    h.app.wait_for("id:inspector-drawer").unwrap();
    h.app.wait_for("notes.md").unwrap();
    h.app.type_text("id:inspector-file-search", "pdf").unwrap();
    h.app
        .wait_for_gone("notes.md", Duration::from_secs(3))
        .unwrap();
    assert!(h.app.screen().shows("A week in Paris.pdf"));

    // Toggle right Inspector drawer closed again.
    h.app.press("id:inspector-toggle-btn").unwrap();
    h.app
        .wait_for_gone("id:inspector-drawer", Duration::from_secs(3))
        .unwrap();

    // Open Settings and toggle Light -> Dark -> System.
    h.app.press("id:settings-btn").unwrap();
    h.app.wait_for("id:appearance-light").unwrap();
    h.app.press("id:appearance-light").unwrap();
    h.app.press("id:appearance-dark").unwrap();
    h.app.press("id:appearance-system").unwrap();

    h.app
        .wait_until("appearance settings persisted", Duration::from_secs(3), |_| {
            let updates = &h.state.lock().unwrap().settings_updates;
            updates.iter().any(|u| u["appearance"] == "light")
                && updates.iter().any(|u| u["appearance"] == "dark")
                && updates.iter().any(|u| u["appearance"] == "system")
        })
        .unwrap();
}

#[test]
fn onboarding_skip_enters_workspace_and_configures_provider_in_settings() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = spawn_test_app_with(true, true);

    h.app.wait_for("Welcome to MiuMiu").unwrap();
    h.app.press("id:onboarding-skip-btn").unwrap();

    h.app.wait_for("id:open-settings-cta").unwrap();
    assert!(!h.state.lock().unwrap().needs_setup);
    assert!(h.app.screen().shows("Configure model"));
    assert!(h.app.screen().shows("Open Settings"));

    h.app.press("id:open-settings-cta").unwrap();
    h.app.wait_for("id:provider-key-openai").unwrap();
    h.app
        .type_text("id:provider-key-openai", "sk-later-1234")
        .unwrap();
    h.app.press("id:save-settings-btn").unwrap();
    h.app.wait_for("Settings saved.").unwrap();

    h.app.press("id:settings-back-btn").unwrap();
    h.app.wait_for("GPT-4o mini").unwrap();
    assert!(!h.app.screen().matches("id:open-settings-cta").unwrap());
}
