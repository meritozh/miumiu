use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use base64::Engine;
use futures::StreamExt;
use miumiu_contracts::session::{
    extract_turn_artifacts, mime_type_for_path, ArtifactRef, AttachmentRef, ConversationTurnRecord,
};
pub use miumiu_contracts::daemon::{
    SetupProviderOption, DAEMON_API_VERSION, DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER,
    MEMORY_OPERATOR_CAPABILITY_HEADER,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

const MAX_SSE_BUFFER_BYTES: usize = 1024 * 1024;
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
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EnrichedTurn {
    #[serde(flatten)]
    turn: ConversationTurnRecord,
    artifacts: Vec<ArtifactRef>,
}

impl DaemonHttpClient {
    pub(crate) fn new(conn: DaemonConnection) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("daemon HTTP client");
        Self {
            http,
            conn,
            active_requests: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn url(&self, path: &str) -> String {
        let base = self.conn.base_url.trim_end_matches('/');
        if path.starts_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        }
    }

    fn authorize(&self, mut builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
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

    async fn decode_value(&self, response: reqwest::Response) -> anyhow::Result<Value> {
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                if let Some(msg) = val.get("error").and_then(Value::as_str) {
                    anyhow::bail!("HTTP {}: {msg}", status.as_u16());
                }
            }
            anyhow::bail!("HTTP {}: {}", status.as_u16(), text.trim());
        }
        if text.trim().is_empty() {
            return Ok(json!({ "ok": true }));
        }
        serde_json::from_str(&text).with_context(|| format!("invalid JSON response: {text}"))
    }

    pub(crate) async fn get_json(&self, path: &str) -> anyhow::Result<Value> {
        let resp = self
            .authorize(self.http.get(self.url(path)))
            .send()
            .await?;
        self.decode_value(resp).await
    }

    pub(crate) async fn get_json_query(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> anyhow::Result<Value> {
        let resp = self
            .authorize(self.http.get(self.url(path)).query(query))
            .send()
            .await?;
        self.decode_value(resp).await
    }

    pub(crate) async fn send_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<Value> {
        let resp = self
            .authorize(self.http.request(method, self.url(path)).json(body))
            .send()
            .await?;
        self.decode_value(resp).await
    }

    pub(crate) async fn load_session(
        &self,
        session_id: &str,
        workspace_root: &str,
    ) -> anyhow::Result<Value> {
        let encoded_id = encode_segment(session_id)?;
        let path = format!("/v1/sessions/{encoded_id}");
        '_attempts: for _attempt in 0..3 {
            let mut merged_turns: Vec<ConversationTurnRecord> = Vec::new();
            let mut merged_tools: Vec<Value> = Vec::new();
            let mut cursor: Option<String> = None;
            let mut seen_cursors = HashSet::new();

            loop {
                let resp = if let Some(ref c) = cursor {
                    self.authorize(self.http.get(self.url(&path)).query(&[("cursor", c)]))
                        .send()
                        .await?
                } else {
                    self.authorize(self.http.get(self.url(&path))).send().await?
                };
                if resp.status() == reqwest::StatusCode::CONFLICT && cursor.is_some() {
                    continue '_attempts;
                }
                let raw = self.decode_value(resp).await?;
                let page: RawSessionPage = serde_json::from_value(raw)?;
                anyhow::ensure!(page.session_id == session_id, "session identity changed");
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
        let has_non_empty_message = map
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if let Some(text) = map
            .remove("text")
            .and_then(|v| v.as_str().map(str::to_owned))
        {
            if !has_non_empty_message {
                map.insert("message".into(), Value::String(text));
            }
        }
        if let Some(message) = map.get("message").and_then(Value::as_str).map(str::to_owned) {
            if !map.contains_key("canonicalMessage") {
                map.insert("canonicalMessage".into(), Value::String(message.clone()));
            }
            if !map.contains_key("modelMessage") {
                map.insert("modelMessage".into(), Value::String(message));
            }
        }
        if !map.contains_key("messageId") {
            map.insert(
                "messageId".into(),
                Value::String(uuid::Uuid::new_v4().to_string()),
            );
        }
        if !map.contains_key("inputKind") {
            map.insert("inputKind".into(), Value::String("followup".into()));
        }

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
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                if let Some(msg) = val.get("error").or_else(|| val.get("code")).and_then(Value::as_str) {
                    anyhow::bail!("HTTP {}: {msg}", status.as_u16());
                }
            }
            anyhow::bail!("HTTP {}: {}", status.as_u16(), text.trim());
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if content_type.contains("application/json") {
            let val = self.decode_value(resp).await?;
            let _ = tx.send(
                json!({
                    "type": "replay",
                    "sessionId": session_id,
                    "requestId": req_id,
                    "data": val,
                })
                .to_string(),
            );
            return Ok(json!({ "requestId": req_id, "replay": true }));
        }

        {
            let mut active = self.active_requests.lock().unwrap_or_else(|e| e.into_inner());
            active.insert(session_id.to_owned(), req_id.clone());
        }
        let _ = tx.send(
            json!({
                "type": "request_started",
                "sessionId": session_id,
                "requestId": req_id,
            })
            .to_string(),
        );

        let result = pump_sse_response(resp, |event_type, data| {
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

        {
            let mut active = self.active_requests.lock().unwrap_or_else(|e| e.into_inner());
            if active.get(session_id).is_some_and(|id| id == &req_id) {
                active.remove(session_id);
            }
        }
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
        let encoded = encode_segment(session_id)?;
        let resp = self
            .authorize(
                self.http
                    .post(self.url(&format!("/chat/{encoded}/cancel")))
                    .header(DAEMON_REQUEST_ID_HEADER, &req_id),
            )
            .send()
            .await?;
        self.decode_value(resp).await
    }

    pub(crate) async fn edit_and_resubmit(
        &self,
        session_id: &str,
        run_id: &str,
        payload: Value,
        tx: mpsc::UnboundedSender<String>,
    ) -> anyhow::Result<Value> {
        let encoded = encode_segment(session_id)?;
        self.send_json(
            reqwest::Method::POST,
            &format!("/v1/sessions/{encoded}/history"),
            &json!({
                "operation": "truncate_from",
                "runId": run_id,
            }),
        )
        .await?;
        self.stream_chat(session_id, payload, tx).await
    }

    pub(crate) async fn stream_events(
        &self,
        session_id: &str,
        tx: mpsc::UnboundedSender<String>,
        mut cancel_rx: oneshot::Receiver<()>,
    ) {
        let resp = match self
            .authorize(
                self.http
                    .get(self.url("/v1/events"))
                    .query(&[("scope", "chat"), ("sessionId", session_id)]),
            )
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => resp,
            Ok(resp) => {
                let _ = tx.send(
                    json!({
                        "type": "stream_error",
                        "message": format!("events stream returned HTTP {}", resp.status().as_u16()),
                    })
                    .to_string(),
                );
                return;
            }
            Err(error) => {
                let _ = tx.send(
                    json!({
                        "type": "stream_error",
                        "message": error.to_string(),
                    })
                    .to_string(),
                );
                return;
            }
        };

        let mut stream = resp.bytes_stream();
        let mut decoder = SseDecoder::default();
        loop {
            let next = tokio::select! {
                _ = &mut cancel_rx => return,
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = next else {
                return;
            };
            let chunk = match chunk {
                Ok(c) => c,
                Err(_) => return,
            };
            for byte in chunk {
                let frame = match decoder.push(byte) {
                    Ok(Some(f)) => f,
                    Ok(None) => continue,
                    Err(_) => return,
                };
                let (event_type, data) = sse_fields(&frame);
                if event_type != "runtime" {
                    continue;
                }
                let Some(data) = data else {
                    continue;
                };
                let parsed = serde_json::from_str::<Value>(&data)
                    .unwrap_or_else(|_| Value::String(data));
                let msg = json!({
                    "type": "runtime",
                    "data": parsed,
                })
                .to_string();
                if tx.send(msg).is_err() {
                    return;
                }
            }
        }
    }
}

pub(crate) fn encode_segment(value: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        !value.is_empty() && !matches!(value, "." | "..") && !value.chars().any(char::is_control),
        "invalid path segment"
    );
    let mut url = reqwest::Url::parse("http://localhost/")?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid URL segments"))?
        .push(value);
    Ok(url.path().trim_start_matches('/').to_string())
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
    let trimmed = path.trim();
    let ws_trimmed = workspace_root.trim();
    if trimmed.is_empty() || ws_trimmed.is_empty() {
        return Ok(None);
    }
    let Some(canonical) = miumiu_contracts::session::confine_existing_to_workspace(
        Path::new(trimmed),
        Path::new(ws_trimmed),
    ) else {
        return Ok(None);
    };
    let meta = match std::fs::metadata(&canonical) {
        Ok(m) if m.is_file() && m.len() <= MAX_IMAGE_DATA_URL_BYTES => m,
        _ => return Ok(None),
    };
    let _ = meta;
    let (mime_type, is_image) = mime_type_for_path(&canonical);
    let Some(mime) = mime_type else {
        return Ok(None);
    };
    if !is_image && mime != "image/svg+xml" {
        return Ok(None);
    }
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

async fn pump_sse_response<F>(resp: reqwest::Response, mut on_event: F) -> anyhow::Result<()>
where
    F: FnMut(&str, &str) -> bool,
{
    let mut stream = resp.bytes_stream();
    let mut decoder = SseDecoder::default();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        for byte in chunk {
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
    Ok(())
}

#[derive(Default)]
struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    fn push(&mut self, byte: u8) -> anyhow::Result<Option<String>> {
        anyhow::ensure!(
            self.buffer.len() < MAX_SSE_BUFFER_BYTES,
            "daemon SSE frame exceeded buffer limit"
        );
        self.buffer.push(byte);
        let delimiter = if self.buffer.ends_with(b"\r\n\r\n") {
            4
        } else if self.buffer.ends_with(b"\n\n") {
            2
        } else {
            return Ok(None);
        };
        let frame = std::str::from_utf8(&self.buffer[..self.buffer.len() - delimiter])?
            .replace("\r\n", "\n");
        self.buffer.clear();
        Ok(Some(frame))
    }
}

fn sse_fields(frame: &str) -> (&str, Option<String>) {
    let mut event_type = "";
    let mut data: Option<String> = None;
    for line in frame.split('\n') {
        if let Some(value) = line.strip_prefix("event:") {
            event_type = value.trim();
        } else if let Some(value) = line
            .strip_prefix("data:")
            .or_else(|| (line == "data").then_some(""))
        {
            let value = value.strip_prefix(' ').unwrap_or(value);
            match &mut data {
                Some(existing) => {
                    existing.push('\n');
                    existing.push_str(value);
                }
                None => data = Some(value.to_owned()),
            }
        }
    }
    if data.is_none() && matches!(event_type, "text_delta" | "reasoning") {
        data = Some(String::new());
    }
    (event_type, data)
}
