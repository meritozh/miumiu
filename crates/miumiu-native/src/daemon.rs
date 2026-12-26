use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use futures::StreamExt;
use miumiu_contracts::approval::{ApprovalAnswer, ApprovalList, ApprovalResolution};
use miumiu_contracts::harness::{
    HarnessSelection, ReconcileRequest, RoutingDecision, SessionHarness, SessionHarnessUpdate,
};
use miumiu_contracts::session::{
    extract_turn_artifacts, mime_type_for_path, ArtifactRef, AttachmentRef, ConversationTurnRecord,
};
pub use miumiu_contracts::daemon::{
    path_segment, sse_fields, SetupProviderOption, SseDecoder, DAEMON_API_VERSION,
    DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

const MAX_IMAGE_DATA_URL_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonConnection {
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    pub memory_operator_capability: String,
    pub data_root: String,
}

#[derive(Clone)]
pub(crate) struct DaemonHttpClient {
    http: reqwest::Client,
    conn: DaemonConnection,
    active_requests: Arc<Mutex<HashMap<String, String>>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSessionPage {
    session_id: String,
    conversations: Vec<ConversationTurnRecord>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    next_cursor: Option<String>,
    #[serde(default)]
    expired_at_ts: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EnrichedTurn {
    #[serde(flatten)]
    turn: ConversationTurnRecord,
    artifacts: Vec<ArtifactRef>,
}

pub(crate) fn validate_daemon_path(path: &str) -> anyhow::Result<&str> {
    anyhow::ensure!(
        path.starts_with('/')
            && !path.starts_with("//")
            && !path.contains("://")
            && !path.contains('\\')
            && !path.contains('#')
            && !path.chars().any(|c| c.is_control() || c.is_whitespace()),
        "invalid daemon path"
    );
    let path_only = path.split('?').next().unwrap_or(path);
    for seg in path_only.split('/') {
        let lower = seg.to_ascii_lowercase();
        let norm = lower.replace("%2e", ".");
        anyhow::ensure!(
            norm != "." && norm != "..",
            "path traversal is not allowed in daemon request"
        );
    }
    Ok(path)
}

pub(crate) fn parse_http_method(method: &str) -> anyhow::Result<reqwest::Method> {
    match method {
        "GET" => Ok(reqwest::Method::GET),
        "POST" => Ok(reqwest::Method::POST),
        "PUT" => Ok(reqwest::Method::PUT),
        "PATCH" => Ok(reqwest::Method::PATCH),
        "DELETE" => Ok(reqwest::Method::DELETE),
        _ => anyhow::bail!("unsupported daemon HTTP method `{method}`"),
    }
}

pub(crate) fn build_http_client(timeout: Option<Duration>) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder.build().context("failed to build daemon HTTP client")
}

pub(crate) async fn decode_json_response(resp: reqwest::Response) -> anyhow::Result<Value> {
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("{}", format_http_error(status, &text));
    }
    if text.trim().is_empty() {
        return Ok(json!({ "ok": true }));
    }
    serde_json::from_str(&text).with_context(|| format!("invalid JSON response: {text}"))
}

fn format_http_error(status: reqwest::StatusCode, text: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if let Some(msg) = val
            .get("error")
            .or_else(|| val.get("code"))
            .and_then(Value::as_str)
        {
            return format!("HTTP {}: {msg}", status.as_u16());
        }
    }
    format!("HTTP {}: {}", status.as_u16(), text.trim())
}

impl DaemonHttpClient {
    pub(crate) fn new(conn: DaemonConnection) -> Self {
        Self::with_timeout(conn, None).expect("daemon HTTP client")
    }

    pub(crate) fn with_timeout(
        conn: DaemonConnection,
        timeout: Option<Duration>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            http: build_http_client(timeout)?,
            conn,
            active_requests: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(crate) fn raw(&self) -> &reqwest::Client {
        &self.http
    }

    pub(crate) fn conn(&self) -> &DaemonConnection {
        &self.conn
    }

    fn url(&self, path: &str) -> String {
        let base = self.conn.base_url.trim_end_matches('/');
        if path.starts_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        }
    }

    pub(crate) fn authorize(&self, mut builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        builder = builder
            .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
            .header(
                MEMORY_OPERATOR_CAPABILITY_HEADER,
                &self.conn.memory_operator_capability,
            );
        if let Some(ref token) = self.conn.auth_token {
            if !token.is_empty() {
                builder = builder.bearer_auth(token);
            }
        }
        builder
    }

    pub(crate) async fn get_json(&self, path: &str) -> anyhow::Result<Value> {
        self.request_json(reqwest::Method::GET, path, None).await
    }

    pub(crate) async fn request_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Value> {
        let mut req = self.authorize(self.http.request(method, self.url(path)));
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req.send().await?;
        decode_json_response(resp).await
    }

    /// Sends `body` and reads the reply as `T`: both shapes the daemon takes
    /// from miumiu-contracts, so a reply that drifted from them fails here.
    async fn exchange<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
    ) -> anyhow::Result<T> {
        let mut req = self.authorize(self.http.request(method, self.url(path)));
        if let Some(body) = body {
            req = req.json(body);
        }
        let reply = decode_json_response(req.send().await?).await?;
        serde_json::from_value(reply).with_context(|| format!("unexpected daemon reply to {path}"))
    }

    /// Everything that waits for the owner (`GET /v1/approvals`).
    pub(crate) async fn approvals(&self) -> anyhow::Result<ApprovalList> {
        self.exchange::<(), _>(reqwest::Method::GET, "/v1/approvals", None).await
    }

    /// Answers the request `id` where it waits; the daemon replies with its
    /// resolution, or refuses (HTTP 404) once it no longer waits.
    pub(crate) async fn answer_approval(
        &self,
        id: &str,
        answer: &ApprovalAnswer,
    ) -> anyhow::Result<ApprovalResolution> {
        let path = format!("/v1/approvals/{}", path_segment(id)?);
        self.exchange(reqwest::Method::POST, &path, Some(answer)).await
    }

    /// Changes the session's own harness settings as `update` says (a setting
    /// it names as `null` clears); the daemon replies with them as saved.
    pub(crate) async fn update_session_harness(
        &self,
        session_id: &str,
        update: &SessionHarnessUpdate,
    ) -> anyhow::Result<SessionHarness> {
        let path = format!("/v1/sessions/{}/harness", path_segment(session_id)?);
        self.exchange(reqwest::Method::POST, &path, Some(update)).await
    }

    /// What routing chooses for `selection`: every harness, the mode it would
    /// run at, and why one cannot run.
    pub(crate) async fn harness_candidates(&self, selection: &HarnessSelection) -> anyhow::Result<RoutingDecision> {
        self.exchange(reqwest::Method::POST, "/v1/harness/candidates", Some(selection)).await
    }

    /// Records the owner's account of an attempt that waits for reconciliation;
    /// the daemon replies with the attempt's key and phase, or refuses: HTTP 404
    /// once it no longer waits, 409 when it cannot take this outcome.
    pub(crate) async fn reconcile_attempt(&self, request: &ReconcileRequest) -> anyhow::Result<Value> {
        self.exchange(reqwest::Method::POST, "/v1/harness/attempts/reconcile", Some(request)).await
    }

    pub(crate) async fn load_session(
        &self,
        session_id: &str,
        workspace_root: &str,
    ) -> anyhow::Result<Value> {
        let encoded_id = path_segment(session_id)?;
        let path = format!("/v1/sessions/{encoded_id}");
        '_attempts: for _attempt in 0..3 {
            let mut merged_turns: Vec<ConversationTurnRecord> = Vec::new();
            let mut merged_tools: Vec<Value> = Vec::new();
            let mut cursor: Option<String> = None;
            let mut seen_cursors = HashSet::new();
            let mut expired_at_ts: Option<u64> = None;

            loop {
                let mut builder = self.authorize(self.http.get(self.url(&path)));
                if let Some(ref c) = cursor {
                    builder = builder.query(&[("cursor", c)]);
                }
                let resp = builder.send().await?;
                if resp.status() == reqwest::StatusCode::CONFLICT && cursor.is_some() {
                    continue '_attempts;
                }
                let page: RawSessionPage = serde_json::from_value(decode_json_response(resp).await?)?;
                anyhow::ensure!(page.session_id == session_id, "session identity changed");
                expired_at_ts = expired_at_ts.or(page.expired_at_ts);
                merge_turns(&mut merged_turns, page.conversations)?;
                if merged_tools.is_empty() && !page.tools.is_empty() {
                    merged_tools = page.tools;
                } else {
                    merged_tools.extend(page.tools);
                }
                cursor = page.next_cursor;
                let Some(ref next) = cursor else {
                    let ws_path = Path::new(workspace_root);
                    let turns: Vec<EnrichedTurn> = merged_turns
                        .into_iter()
                        .map(|turn| {
                            let artifacts = extract_turn_artifacts(&turn, ws_path);
                            EnrichedTurn { turn, artifacts }
                        })
                        .collect();
                    return Ok(json!({
                        "sessionId": session_id,
                        "turns": turns,
                        "tools": merged_tools,
                        "expiredAtTs": expired_at_ts,
                    }));
                };
                anyhow::ensure!(
                    seen_cursors.insert(next.clone()),
                    "daemon repeated a session cursor"
                );
            }
        }
        anyhow::bail!("session changed during pagination")
    }

    pub(crate) async fn stream_chat(
        &self,
        session_id: &str,
        mut payload: Value,
        tx: mpsc::UnboundedSender<String>,
    ) -> anyhow::Result<Value> {
        let map = payload
            .as_object_mut()
            .context("chat payload must be a JSON object")?;
        map.insert("sessionId".into(), Value::String(session_id.to_owned()));
        let has_msg = map
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if let Some(text) = map.remove("text").and_then(|v| v.as_str().map(str::to_owned)) {
            if !has_msg {
                map.insert("message".into(), Value::String(text));
            }
        }
        if let Some(message) = map.get("message").and_then(Value::as_str).map(str::to_owned) {
            map.entry("canonicalMessage")
                .or_insert_with(|| Value::String(message.clone()));
            map.entry("modelMessage")
                .or_insert_with(|| Value::String(message));
        }
        map.entry("messageId")
            .or_insert_with(|| Value::String(uuid::Uuid::new_v4().to_string()));
        map.entry("inputKind")
            .or_insert_with(|| Value::String("followup".into()));

        let resp = self
            .authorize(
                self.http
                    .post(self.url("/chat"))
                    .header("x-miumiu-harness-drafts", "1")
                    .json(&payload),
            )
            .send()
            .await?;
        let status = resp.status();
        let req_id = resp
            .headers()
            .get(DAEMON_REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("{}", format_http_error(status, &text));
        }

        let is_json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("application/json"));
        if is_json {
            let val = decode_json_response(resp).await?;
            let _ = tx.send(
                json!({ "type": "replay", "sessionId": session_id, "requestId": req_id, "data": val })
                    .to_string(),
            );
            return Ok(json!({ "requestId": req_id, "replay": true }));
        }

        self.active_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_owned(), req_id.clone());
        let _ = tx.send(
            json!({ "type": "request_started", "sessionId": session_id, "requestId": req_id })
                .to_string(),
        );

        let result = pump_sse_response(resp, None, |event_type, data| {
            let parsed_data = if matches!(event_type, "text_delta" | "reasoning" | "done" | "error") {
                Value::String(data.to_owned())
            } else {
                serde_json::from_str::<Value>(data).unwrap_or_else(|_| Value::String(data.to_owned()))
            };
            tx.send(
                json!({
                    "type": event_type,
                    "sessionId": session_id,
                    "requestId": req_id,
                    "data": parsed_data,
                })
                .to_string(),
            )
            .is_ok()
        })
        .await;

        let mut active = self.active_requests.lock().unwrap_or_else(|e| e.into_inner());
        if active.get(session_id).is_some_and(|id| id == &req_id) {
            active.remove(session_id);
        }
        drop(active);
        result?;
        Ok(json!({ "requestId": req_id, "replay": false }))
    }

    pub(crate) async fn cancel_turn(
        &self,
        session_id: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        let req_id = request_id
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                self.active_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(session_id)
                    .cloned()
            })
            .context("no active requestId to cancel")?;
        let encoded = path_segment(session_id)?;
        let resp = self
            .authorize(
                self.http
                    .post(self.url(&format!("/chat/{encoded}/cancel")))
                    .header(DAEMON_REQUEST_ID_HEADER, &req_id),
            )
            .send()
            .await?;
        decode_json_response(resp).await
    }

    pub(crate) async fn stream_events(
        &self,
        session_id: &str,
        tx: mpsc::UnboundedSender<String>,
        cancel_rx: oneshot::Receiver<()>,
    ) {
        let send_err = |msg: String| {
            let _ = tx.send(json!({ "type": "stream_error", "message": msg }).to_string());
        };
        let resp = match self
            .authorize(
                self.http
                    .get(self.url("/v1/events"))
                    // `harness` adds `harness_changed`: the session's settings and latest attempt.
                    .query(&[("scope", "chat"), ("sessionId", session_id), ("harness", "true")]),
            )
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => resp,
            Ok(resp) => {
                send_err(format!("events stream returned HTTP {}", resp.status().as_u16()));
                return;
            }
            Err(error) => {
                send_err(error.to_string());
                return;
            }
        };
        let _ = pump_sse_response(resp, Some(cancel_rx), |event_type, data| {
            if event_type != "runtime" {
                return true;
            }
            let parsed =
                serde_json::from_str::<Value>(data).unwrap_or_else(|_| Value::String(data.to_owned()));
            tx.send(json!({ "type": "runtime", "data": parsed }).to_string())
                .is_ok()
        })
        .await;
    }
}

pub(crate) fn attachments_from_paths(paths: Vec<PathBuf>) -> Vec<AttachmentRef> {
    paths
        .into_iter()
        .filter_map(|p| {
            let canonical = std::fs::canonicalize(&p).unwrap_or(p);
            let meta = std::fs::metadata(&canonical).ok()?;
            if !meta.is_file() {
                return None;
            }
            let (mime_type, is_image) = mime_type_for_path(&canonical);
            let name = canonical
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment")
                .to_string();
            Some(AttachmentRef {
                path: canonical.to_string_lossy().into_owned(),
                name,
                mime_type,
                size_bytes: Some(meta.len()),
                is_image,
            })
        })
        .collect()
}

pub(crate) fn read_image_data_url(
    path: &str,
    workspace_root: &str,
) -> anyhow::Result<Option<String>> {
    let (trimmed, ws_trimmed) = (path.trim(), workspace_root.trim());
    if trimmed.is_empty() || ws_trimmed.is_empty() {
        return Ok(None);
    }
    let Some(canonical) = miumiu_contracts::session::confine_existing_to_workspace(
        Path::new(trimmed),
        Path::new(ws_trimmed),
    ) else {
        return Ok(None);
    };
    let Ok(meta) = std::fs::metadata(&canonical) else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() > MAX_IMAGE_DATA_URL_BYTES {
        return Ok(None);
    }
    let (mime_type, is_image) = mime_type_for_path(&canonical);
    let Some(mime) = mime_type.filter(|m| is_image || *m == "image/svg+xml") else {
        return Ok(None);
    };
    let bytes = std::fs::read(&canonical)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Some(format!("data:{mime};base64,{encoded}")))
}

fn merge_turns(
    acc: &mut Vec<ConversationTurnRecord>,
    incoming: Vec<ConversationTurnRecord>,
) -> anyhow::Result<()> {
    for mut turn in incoming {
        if let Some(prev) = acc.last_mut().filter(|last| last.run_id == turn.run_id) {
            if let (Some(last), Some(first)) = (prev.items.last(), turn.items.first()) {
                anyhow::ensure!(
                    first.sequence > last.sequence,
                    "session page repeated or reordered items"
                );
            }
            prev.items.append(&mut turn.items);
        } else {
            acc.push(turn);
        }
    }
    Ok(())
}

async fn pump_sse_response<F>(
    resp: reqwest::Response,
    mut cancel_rx: Option<oneshot::Receiver<()>>,
    mut on_event: F,
) -> anyhow::Result<()>
where
    F: FnMut(&str, &str) -> bool,
{
    let mut stream = resp.bytes_stream();
    let mut decoder = SseDecoder::default();
    loop {
        let next = match cancel_rx.as_mut() {
            Some(rx) => tokio::select! {
                _ = rx => return Ok(()),
                chunk = stream.next() => chunk,
            },
            None => stream.next().await,
        };
        let Some(chunk) = next else {
            return Ok(());
        };
        for byte in chunk? {
            if let Some(frame) = decoder.push(byte)? {
                let (event_type, data) = sse_fields(&frame);
                if let Some(data) = data.filter(|_| !event_type.is_empty()) {
                    if !on_event(event_type, &data) {
                        return Ok(());
                    }
                }
            }
        }
    }
}
