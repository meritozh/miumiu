//! NSH TSX native module bridge (`"miumiu/native"`) and host abstractions for MiuMiu desktop.

mod daemon;
mod host;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use anyhow::Context;
pub use daemon::{DaemonConnection, SetupProviderOption};
use daemon::{attachments_from_paths, encode_segment, read_image_data_url, DaemonHttpClient};
pub use host::LocalDaemonHost;
use nsh_core::element::{open_path as nsh_open_path, pick_paths, reveal_path, set_clipboard};
use nsh_core::file_dialog::OpenDialog;
use nsh_core::prelude::*;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchState {
    pub needs_setup: bool,
    pub appearance: String,
    pub data_root: String,
    pub setup_providers: Vec<SetupProviderOption>,
}

/// Platform and daemon operations injected by the host binary (`miumiu`).
/// Kept as a trait so `crates/miumiu-native` stays decoupled from root `miumiu`
/// and remains independently testable with mock or embedded daemons.
pub trait DaemonHost: Send + Sync + 'static {
    fn data_root(&self) -> String;
    fn config_needs_setup(&self) -> bool;
    fn setup_providers(&self) -> Vec<SetupProviderOption>;
    fn ensure_daemon(&self) -> anyhow::Result<DaemonConnection>;
    fn submit_setup(&self, payload: Value) -> anyhow::Result<Value>;
    fn skip_setup(&self) -> anyhow::Result<Value>;
    fn initial_appearance(&self) -> String;

    fn launch_state(&self) -> anyhow::Result<LaunchState> {
        Ok(LaunchState {
            needs_setup: self.config_needs_setup(),
            appearance: self.initial_appearance(),
            data_root: self.data_root(),
            setup_providers: self.setup_providers(),
        })
    }
}

static HOST: RwLock<Option<Arc<dyn DaemonHost>>> = RwLock::new(None);
static CLIENT: RwLock<Option<DaemonHttpClient>> = RwLock::new(None);
static ENSURE_CLIENT_LOCK: Mutex<()> = Mutex::new(());
static TOKIO_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

pub(crate) fn tokio_rt() -> &'static tokio::runtime::Runtime {
    TOKIO_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("miumiu-native-io")
            .build()
            .expect("tokio runtime for miumiu-native")
    })
}

/// Install or replace the active `DaemonHost` implementation.
pub fn install_host(host: Arc<dyn DaemonHost>) {
    *HOST.write().unwrap_or_else(|e| e.into_inner()) = Some(host);
    *CLIENT.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Reset any explicitly installed `DaemonHost` so subsequent calls use [`LocalDaemonHost`].
pub fn reset_host() {
    *HOST.write().unwrap_or_else(|e| e.into_inner()) = None;
    *CLIENT.write().unwrap_or_else(|e| e.into_inner()) = None;
}

fn current_host() -> Arc<dyn DaemonHost> {
    if let Some(host) = HOST.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return host;
    }
    let mut guard = HOST.write().unwrap_or_else(|e| e.into_inner());
    if let Some(host) = guard.as_ref() {
        return host.clone();
    }
    let host: Arc<dyn DaemonHost> = Arc::new(LocalDaemonHost::from_env());
    *guard = Some(host.clone());
    host
}

fn cached_client() -> Option<DaemonHttpClient> {
    CLIENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn ensure_client() -> anyhow::Result<DaemonHttpClient> {
    if let Some(client) = cached_client() {
        return Ok(client);
    }
    let _guard = ENSURE_CLIENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(client) = cached_client() {
        return Ok(client);
    }
    let host = current_host();
    let conn = host.ensure_daemon()?;
    let client = DaemonHttpClient::new(conn);
    *CLIENT.write().unwrap_or_else(|e| e.into_inner()) = Some(client.clone());
    Ok(client)
}

async fn ensure_client_async() -> anyhow::Result<DaemonHttpClient> {
    if let Some(client) = cached_client() {
        return Ok(client);
    }
    tokio::task::spawn_blocking(ensure_client)
        .await
        .map_err(|e| anyhow::anyhow!("join error: {e}"))?
}

fn reset_cached_client() {
    *CLIENT.write().unwrap_or_else(|e| e.into_inner()) = None;
}

fn spawn_later<T, F>(fut: F) -> Later<T>
where
    T: nsh_core::element::Ret + Send + 'static,
    F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    tokio_rt().spawn(async move {
        let res = fut.await.map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
    Later::new(async move {
        match rx.await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Err(err),
            Err(_) => Err("background task cancelled".to_string()),
        }
    })
}

fn spawn_json_later<F>(fut: F) -> Later<String>
where
    F: std::future::Future<Output = anyhow::Result<Value>> + Send + 'static,
{
    spawn_later(async move {
        let val = fut.await?;
        Ok(val.to_string())
    })
}

/// Registers MiuMiu's native bridge (`"miumiu/native"`) for NSH TSX components.
#[native_module("miumiu/native")]
pub fn native(registry: &mut Registry) {
    registry.module::<MiuMiuNative>();
}

/// Native daemon & desktop helpers exposed to MiuMiu TSX (`import { MiuMiuNative } from "miumiu/native"`).
#[module]
pub struct MiuMiuNative;

#[module]
impl MiuMiuNative {
    /// Returns `{ needsSetup, appearance, dataRoot, setupProviders }` for startup routing.
    pub fn get_launch_state() -> Later<String> {
        spawn_json_later(async {
            let payload = tokio::task::spawn_blocking(|| current_host().launch_state())
                .await
                .map_err(|e| anyhow::anyhow!("join error: {e}"))??;
            serde_json::to_value(payload).map_err(Into::into)
        })
    }

    /// Saves first-run setup configuration and resets any stale daemon client cache.
    pub fn submit_setup(payload_json: String) -> Later<String> {
        spawn_json_later(async move {
            let payload: Value =
                serde_json::from_str(&payload_json).context("invalid setup JSON")?;
            reset_cached_client();
            tokio::task::spawn_blocking(move || current_host().submit_setup(payload))
                .await
                .map_err(|e| anyhow::anyhow!("join error: {e}"))?
        })
    }

    /// Skips initial model provider setup so the desktop can enter the main workspace immediately.
    pub fn skip_setup() -> Later<String> {
        spawn_json_later(async move {
            reset_cached_client();
            tokio::task::spawn_blocking(|| current_host().skip_setup())
                .await
                .map_err(|e| anyhow::anyhow!("join error: {e}"))?
        })
    }

    /// Starts or connects to the local MiuMiu daemon and returns `{ bootstrap, settings }`.
    pub fn connect_bootstrap() -> Later<String> {
        spawn_json_later(async {
            let client = ensure_client_async().await?;
            let (bootstrap, settings) =
                tokio::try_join!(client.get_json("/v1/bootstrap"), client.get_json("/v1/settings"))?;
            Ok(json!({
                "bootstrap": bootstrap,
                "settings": settings,
            }))
        })
    }

    /// Lists all durable projects (`GET /v1/projects`).
    pub fn list_projects() -> Later<String> {
        spawn_json_later(async {
            let client = ensure_client_async().await?;
            let val = client.get_json("/v1/projects").await?;
            Ok(val.get("projects").cloned().unwrap_or(val))
        })
    }

    /// Creates a new project (`POST /v1/projects`).
    pub fn create_project(payload_json: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let body: Value =
                serde_json::from_str(&payload_json).context("invalid createProject payload")?;
            client
                .send_json(reqwest::Method::POST, "/v1/projects", &body)
                .await
        })
    }

    /// Updates a project (`PATCH /v1/projects/{project_id}`).
    pub fn update_project(project_id: String, payload_json: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let encoded = encode_segment(&project_id)?;
            let body: Value =
                serde_json::from_str(&payload_json).context("invalid updateProject payload")?;
            client
                .send_json(reqwest::Method::PATCH, &format!("/v1/projects/{encoded}"), &body)
                .await
        })
    }

    /// Deletes a project (`DELETE /v1/projects/{project_id}`).
    pub fn delete_project(project_id: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let encoded = encode_segment(&project_id)?;
            client
                .send_json(
                    reqwest::Method::DELETE,
                    &format!("/v1/projects/{encoded}"),
                    &json!({}),
                )
                .await
        })
    }

    /// Loads a paginated session snapshot and computes per-turn file/image artifacts.
    pub fn load_session(session_id: String, workspace_root: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            client.load_session(&session_id, &workspace_root).await
        })
    }

    /// Creates a new chat session (`POST /chat/new`), optionally scoped to a project.
    pub fn create_session(payload_json: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let body: Value =
                serde_json::from_str(&payload_json).context("invalid createSession payload")?;
            client
                .send_json(reqwest::Method::POST, "/chat/new", &body)
                .await
        })
    }

    /// Updates session title or project assignment (`PATCH /v1/sessions/{session_id}`).
    pub fn update_session(session_id: String, payload_json: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let encoded = encode_segment(&session_id)?;
            let body: Value =
                serde_json::from_str(&payload_json).context("invalid updateSession payload")?;
            client
                .send_json(reqwest::Method::PATCH, &format!("/v1/sessions/{encoded}"), &body)
                .await
        })
    }

    /// Deletes a chat session (`DELETE /v1/sessions/{session_id}`).
    pub fn delete_session(session_id: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let encoded = encode_segment(&session_id)?;
            client
                .send_json(
                    reqwest::Method::DELETE,
                    &format!("/v1/sessions/{encoded}"),
                    &json!({}),
                )
                .await
        })
    }

    /// Clears a session's history (`POST /v1/sessions/{session_id}/clear`).
    pub fn clear_session(session_id: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let encoded = encode_segment(&session_id)?;
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/v1/sessions/{encoded}/clear"),
                    &json!({}),
                )
                .await
        })
    }

    /// Forks a session up to an optional `upToRunId` (`POST /v1/sessions/{session_id}/fork`).
    pub fn fork_session(session_id: String, payload_json: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let encoded = encode_segment(&session_id)?;
            let body: Value =
                serde_json::from_str(&payload_json).context("invalid forkSession payload")?;
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/v1/sessions/{encoded}/fork"),
                    &body,
                )
                .await
        })
    }

    /// Sends a chat turn (`POST /chat`) and streams SSE events through `onEvent`.
    pub fn send_message(
        session_id: String,
        payload_json: String,
        on_event: Callback<String>,
    ) -> Later<String> {
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<String>();
        let (res_tx, res_rx) = oneshot::channel::<Result<String, String>>();
        tokio_rt().spawn(async move {
            let outcome = async {
                let client = ensure_client_async().await?;
                let payload: Value =
                    serde_json::from_str(&payload_json).context("invalid sendMessage payload")?;
                let res = client.stream_chat(&session_id, payload, ev_tx).await?;
                Ok::<_, anyhow::Error>(res.to_string())
            }
            .await
            .map_err(|e| e.to_string());
            let _ = res_tx.send(outcome);
        });
        Later::new(async move {
            while let Some(ev) = ev_rx.recv().await {
                on_event.post(ev);
            }
            match res_rx.await {
                Ok(res) => res,
                Err(_) => Err("chat stream ended unexpectedly".to_string()),
            }
        })
    }

    /// Cancels the active turn on `session_id`.
    pub fn cancel_turn(session_id: String, request_id: Option<String>) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            client.cancel_turn(&session_id, request_id.as_deref()).await
        })
    }

    /// Truncates the session from `run_id` (`TruncateFrom`) and immediately streams the edited prompt.
    pub fn edit_and_resubmit(
        session_id: String,
        run_id: String,
        payload_json: String,
        on_event: Callback<String>,
    ) -> Later<String> {
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<String>();
        let (res_tx, res_rx) = oneshot::channel::<Result<String, String>>();
        tokio_rt().spawn(async move {
            let outcome = async {
                let client = ensure_client_async().await?;
                let payload: Value =
                    serde_json::from_str(&payload_json).context("invalid editAndResubmit payload")?;
                let res = client
                    .edit_and_resubmit(&session_id, &run_id, payload, ev_tx)
                    .await?;
                Ok::<_, anyhow::Error>(res.to_string())
            }
            .await
            .map_err(|e| e.to_string());
            let _ = res_tx.send(outcome);
        });
        Later::new(async move {
            while let Some(ev) = ev_rx.recv().await {
                on_event.post(ev);
            }
            match res_rx.await {
                Ok(res) => res,
                Err(_) => Err("editAndResubmit stream ended unexpectedly".to_string()),
            }
        })
    }

    /// Updates the live chat route (`provider`, `model`, optional `reasoningEffort`).
    pub fn set_chat_route(payload_json: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let body: Value =
                serde_json::from_str(&payload_json).context("invalid setChatRoute payload")?;
            client
                .send_json(reqwest::Method::POST, "/v1/models/chat-route", &body)
                .await
        })
    }

    /// Lists workspace files scoped to `projectId` / `sessionId` (`GET /v1/workspace/files`).
    pub fn list_workspace_files(
        project_id: Option<String>,
        session_id: Option<String>,
        query: Option<String>,
    ) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let mut params = Vec::new();
            if let Some(pid) = project_id.filter(|s| !s.is_empty()) {
                params.push(("projectId", pid));
            }
            if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
                params.push(("sessionId", sid));
            }
            if let Some(q) = query.filter(|s| !s.is_empty()) {
                params.push(("query", q));
            }
            client.get_json_query("/v1/workspace/files", &params).await
        })
    }

    /// Reads the current persisted settings snapshot (`GET /v1/settings`, secrets masked).
    pub fn get_settings() -> Later<String> {
        spawn_json_later(async {
            let client = ensure_client_async().await?;
            client.get_json("/v1/settings").await
        })
    }

    /// Persists settings (`POST /v1/settings`) and returns `{ saved, restartRequired, settings }`.
    pub fn update_settings(payload_json: String) -> Later<String> {
        spawn_json_later(async move {
            let client = ensure_client_async().await?;
            let body: Value =
                serde_json::from_str(&payload_json).context("invalid updateSettings payload")?;
            client
                .send_json(reqwest::Method::POST, "/v1/settings", &body)
                .await
        })
    }

    /// Subscribes to daemon runtime SSE events (`GET /v1/events?scope=chat&sessionId=...`) until stopped.
    pub fn subscribe_events(
        session_id: String,
        on_event: Callback<String>,
        cx: CallCx<'_>,
    ) -> Stop {
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<String>();
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        tokio_rt().spawn(async move {
            match ensure_client_async().await {
                Ok(client) => client.stream_events(&session_id, ev_tx, cancel_rx).await,
                Err(error) => {
                    let _ = ev_tx.send(
                        json!({
                            "type": "stream_error",
                            "message": error.to_string(),
                        })
                        .to_string(),
                    );
                }
            }
        });
        cx.start(async move {
            while let Some(ev) = ev_rx.recv().await {
                on_event.post(ev);
            }
        });
        Stop::new(move || {
            let _ = cancel_tx.send(());
        })
    }

    /// Opens the native file picker and returns JSON-encoded `AttachmentRef[]`.
    pub fn pick_files(multiple: bool) -> Later<String> {
        Later::new(async move {
            let picked = pick_paths(OpenDialog::files().multiple(multiple)).await?;
            let refs = match picked {
                Some(paths) => attachments_from_paths(paths),
                None => Vec::new(),
            };
            serde_json::to_string(&refs).map_err(|e| e.to_string())
        })
    }

    /// Opens the native folder picker and resolves to the chosen path (or `null` when cancelled).
    pub fn pick_folder() -> Later<Option<String>> {
        Later::new(async move {
            let picked = pick_paths(OpenDialog::folders()).await?;
            Ok::<_, String>(
                picked
                    .and_then(|mut paths| paths.drain(..).next())
                    .map(|p| p.to_string_lossy().into_owned()),
            )
        })
    }

    /// Opens or reveals a local file or folder within `workspace_root` in Finder / default macOS handler.
    pub fn open_path(path: String, reveal: bool, workspace_root: String) -> Later<()> {
        Later::new(async move {
            let pb = resolve_confined_open_path(&path, &workspace_root)?;
            if reveal {
                reveal_path(pb).await
            } else {
                nsh_open_path(pb).await
            }
        })
    }

    /// Copies text to the system clipboard (respecting active test clipboard backends).
    pub fn copy_text(text: String) -> Later<()> {
        Later::new(async move {
            let _ = set_clipboard(text).await;
            Ok::<_, String>(())
        })
    }

    /// Reads a local image (<= 10 MiB) within `workspace_root` into a `data:<mime>;base64,...` URI for safe thumbnail preview.
    pub fn read_image_data_url(path: String, workspace_root: String) -> Later<Option<String>> {
        spawn_later(async move {
            tokio::task::spawn_blocking(move || read_image_data_url(&path, &workspace_root))
                .await
                .map_err(|e| anyhow::anyhow!("join error: {e}"))?
        })
    }
}

fn resolve_confined_open_path(path: &str, workspace_root: &str) -> Result<PathBuf, String> {
    miumiu_contracts::session::confine_existing_to_workspace(
        std::path::Path::new(path.trim()),
        std::path::Path::new(workspace_root.trim()),
    )
    .ok_or_else(|| "refusing to open path outside the active workspace".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    struct MockHost {
        conn: DaemonConnection,
        needs_setup: AtomicBool,
    }

    impl DaemonHost for MockHost {
        fn data_root(&self) -> String {
            self.conn.data_root.clone()
        }
        fn config_needs_setup(&self) -> bool {
            self.needs_setup.load(Ordering::SeqCst)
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
            self.needs_setup.store(false, Ordering::SeqCst);
            Ok(json!({ "saved": true, "restartRequired": false }))
        }
        fn skip_setup(&self) -> anyhow::Result<Value> {
            self.needs_setup.store(false, Ordering::SeqCst);
            Ok(json!({ "saved": true, "restartRequired": false }))
        }
        fn initial_appearance(&self) -> String {
            "system".into()
        }
    }

    struct CapturedRequest {
        method: String,
        path: String,
        head: String,
        body: String,
    }

    impl CapturedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.head.lines().skip(1).find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case(name).then_some(v.trim())
            })
        }
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> CapturedRequest {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 {
                return CapturedRequest {
                    method: String::new(),
                    path: String::new(),
                    head: String::new(),
                    body: String::new(),
                };
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let first_line = head.lines().next().unwrap_or("");
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).to_string();
        CapturedRequest {
            method,
            path,
            head,
            body,
        }
    }

    fn json_http_response(body: &Value) -> String {
        let text = body.to_string();
        format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            text.len(),
            text
        )
    }

    #[test]
    fn host_setup_and_attachments_helpers_work() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("miumiu-native-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let img = dir.join("map.png");
        let pdf = dir.join("A week in Paris.pdf");
        let outside_img = outside.join("secret.png");
        let outside_svg = outside.join("secret.svg");
        std::fs::write(&img, [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(&pdf, b"%PDF-1.4").unwrap();
        std::fs::write(&outside_img, [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(&outside_svg, b"<svg/>").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_img, dir.join("escape.png")).unwrap();
        }

        let refs = attachments_from_paths(vec![img.clone(), pdf.clone()]);
        assert_eq!(refs.len(), 2);
        assert!(refs[0].is_image);
        assert_eq!(refs[0].mime_type.as_deref(), Some("image/png"));
        assert!(!refs[1].is_image);
        assert_eq!(refs[1].mime_type.as_deref(), Some("application/pdf"));

        let ws_str = dir.to_str().unwrap();
        let data_url = read_image_data_url(img.to_str().unwrap(), ws_str)
            .unwrap()
            .unwrap();
        assert!(data_url.starts_with("data:image/png;base64,"));
        assert_eq!(
            read_image_data_url(pdf.to_str().unwrap(), ws_str).unwrap(),
            None
        );
        assert_eq!(
            read_image_data_url(outside_img.to_str().unwrap(), ws_str).unwrap(),
            None
        );
        assert_eq!(
            read_image_data_url(outside_svg.to_str().unwrap(), ws_str).unwrap(),
            None
        );
        #[cfg(unix)]
        {
            assert_eq!(
                read_image_data_url(dir.join("escape.png").to_str().unwrap(), ws_str).unwrap(),
                None
            );
            assert!(resolve_confined_open_path("escape.png", ws_str).is_err());
        }
        assert!(resolve_confined_open_path(img.to_str().unwrap(), ws_str).is_ok());
        assert!(resolve_confined_open_path(outside_img.to_str().unwrap(), ws_str).is_err());

        let host = Arc::new(MockHost {
            conn: DaemonConnection {
                base_url: "http://127.0.0.1:1".into(),
                auth_token: None,
                memory_operator_capability: "cap-test".into(),
                data_root: dir.to_string_lossy().into_owned(),
            },
            needs_setup: AtomicBool::new(true),
        });
        install_host(host.clone());
        assert!(host.config_needs_setup());
        let saved = host.submit_setup(json!({})).unwrap();
        assert_eq!(saved["saved"], true);
        assert!(!host.config_needs_setup());

        reset_host();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn daemon_http_client_loads_artifacts_streams_sse_and_truncates_on_edit() {
        let dir = std::env::temp_dir().join(format!("miumiu-native-http-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = dir.join("A week in Paris.pdf");
        std::fs::write(&pdf, b"%PDF-1.4").unwrap();
        let ws = dir.to_string_lossy().into_owned();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut seen_truncate = false;
            let mut seen_cancel = false;
            let mut seen_chat_payloads: Vec<Value> = Vec::new();
            let mut seen_headers_ok = true;
            for _ in 0..6 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                if req.header(daemon::MEMORY_OPERATOR_CAPABILITY_HEADER) != Some("cap")
                    || req.header(daemon::DAEMON_API_VERSION_HEADER) != Some("2")
                {
                    seen_headers_ok = false;
                }
                let response = if req.method == "GET" && req.path.starts_with("/v1/sessions/s1") {
                    let body = json!({
                        "sessionId": "s1",
                        "tools": [],
                        "conversations": [{
                            "schemaVersion": 1,
                            "sessionId": "s1",
                            "runId": "r1",
                            "runKind": "chat",
                            "status": "completed",
                            "disposition": "visible",
                            "startedAtTs": 1000,
                            "completedAtTs": 10000,
                            "elapsedMs": 9000,
                            "error": null,
                            "items": [
                                {
                                    "itemId": "r1:0",
                                    "sequence": 0,
                                    "revision": 1,
                                    "status": "completed",
                                    "startedAtTs": 1000,
                                    "completedAtTs": 1000,
                                    "content": { "type": "user_message", "text": "Plan Paris" }
                                },
                                {
                                    "itemId": "r1:1",
                                    "sequence": 1,
                                    "revision": 1,
                                    "status": "completed",
                                    "startedAtTs": 1000,
                                    "completedAtTs": 10000,
                                    "content": {
                                        "type": "assistant_message",
                                        "text": "Open [A week in Paris.pdf](A%20week%20in%20Paris.pdf) now."
                                    }
                                }
                            ]
                        }]
                    });
                    json_http_response(&body)
                } else if req.method == "GET" && req.path == "/v1/projects" {
                    json_http_response(&json!({ "projects": [{ "id": "p1", "name": "Paris" }] }))
                } else if req.method == "POST" && req.path == "/v1/sessions/s1/history" {
                    seen_truncate = req.body.contains("truncate_from") && req.body.contains("r1");
                    json_http_response(&json!({ "input": "Plan Paris", "removedMessages": 1 }))
                } else if req.method == "POST" && req.path == "/chat" {
                    let parsed: Value = serde_json::from_str(&req.body).unwrap();
                    seen_chat_payloads.push(parsed);
                    let sse = concat!(
                        "event: reasoning\ndata: Thinking...\n\n",
                        "event: text_delta\ndata: Updated reply\n\n",
                        "event: done\ndata: stop\n\n"
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nx-miumiu-request-id: req-xyz\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                } else if req.method == "POST" && req.path == "/chat/s1/cancel" {
                    seen_cancel = true;
                    json_http_response(&json!({ "ok": true }))
                } else {
                    "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            (seen_truncate, seen_cancel, seen_chat_payloads, seen_headers_ok)
        });

        let client = DaemonHttpClient::new(DaemonConnection {
            base_url: format!("http://{addr}"),
            auth_token: Some("tok".into()),
            memory_operator_capability: "cap".into(),
            data_root: ws.clone(),
        });

        let session = client.load_session("s1", &ws).await.unwrap();
        assert_eq!(session["turns"][0]["artifacts"][0]["name"], "A week in Paris.pdf");
        assert_eq!(session["turns"][0]["elapsedMs"], 9000);

        let projects_raw = client.get_json("/v1/projects").await.unwrap();
        assert_eq!(
            projects_raw.get("projects").cloned().unwrap()[0]["id"],
            "p1"
        );

        let (tx_send, _rx_send) = mpsc::unbounded_channel();
        client
            .stream_chat(
                "s1",
                json!({
                    "text": "Attach this",
                    "attachments": [{
                        "path": pdf.to_string_lossy(),
                        "name": "A week in Paris.pdf",
                        "mimeType": "application/pdf",
                        "sizeBytes": 8,
                        "isImage": false,
                    }]
                }),
                tx_send,
            )
            .await
            .unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let res = client
            .edit_and_resubmit("s1", "r1", json!({ "text": "Edited Paris" }), tx)
            .await
            .unwrap();
        assert_eq!(res["requestId"], "req-xyz");
        let mut types = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            let v: Value = serde_json::from_str(&ev).unwrap();
            types.push(v["type"].as_str().unwrap().to_string());
        }
        assert_eq!(types, vec!["request_started", "reasoning", "text_delta", "done"]);

        client.cancel_turn("s1", Some("req-xyz")).await.unwrap();

        let (seen_truncate, seen_cancel, seen_chat_payloads, seen_headers_ok) =
            server_task.await.unwrap();
        assert!(seen_truncate);
        assert!(seen_cancel);
        assert!(seen_headers_ok);
        assert_eq!(seen_chat_payloads.len(), 2);
        assert!(seen_chat_payloads[0].get("text").is_none());
        assert_eq!(seen_chat_payloads[0]["message"], "Attach this");
        assert_eq!(seen_chat_payloads[0]["canonicalMessage"], "Attach this");
        assert_eq!(seen_chat_payloads[0]["modelMessage"], "Attach this");
        assert_eq!(seen_chat_payloads[0]["attachments"].as_array().unwrap().len(), 1);
        assert!(seen_chat_payloads[1].get("text").is_none());
        assert_eq!(seen_chat_payloads[1]["message"], "Edited Paris");
        assert_eq!(seen_chat_payloads[1]["canonicalMessage"], "Edited Paris");
        assert_eq!(seen_chat_payloads[1]["modelMessage"], "Edited Paris");
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct MockSetupServerHandle {
        port: u16,
        seen_setup_req: Arc<Mutex<Option<Value>>>,
        shutdown_tx: tokio::sync::oneshot::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    fn start_mock_setup_server(paths: &plugin_config::RuntimePaths, cap: &str) -> MockSetupServerHandle {
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let expected_root = paths.root.clone();
        let cap_owned = cap.to_string();
        let configured = Arc::new(AtomicBool::new(false));
        let configured_srv = configured.clone();
        let seen_setup_req = Arc::new(Mutex::new(None::<Value>));
        let seen_setup_req_srv = seen_setup_req.clone();

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio_rt().spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            addr_tx.send(addr).unwrap();
            loop {
                let socket = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => accepted.unwrap().0,
                };
                let mut socket = socket;
                let req = read_http_request(&mut socket).await;
                let response = if req.method == "GET" && req.path == "/health" {
                    let st = if configured_srv.load(Ordering::SeqCst) {
                        "ok"
                    } else {
                        "setup"
                    };
                    let body = json!({ "status": st }).to_string();
                    let proof_header = req
                        .header(miumiu_contracts::daemon::DAEMON_HEALTH_NONCE_HEADER)
                        .map(|nonce| {
                            let proof = miumiu_contracts::daemon::daemon_identity_proof(
                                &cap_owned,
                                daemon::DAEMON_API_VERSION,
                                &expected_root,
                                nonce,
                            );
                            format!(
                                "{}: {proof}\r\n",
                                miumiu_contracts::daemon::DAEMON_IDENTITY_PROOF_HEADER
                            )
                        })
                        .unwrap_or_default();
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n{proof_header}Content-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else if req.method == "GET" && req.path == "/v1/setup/status" {
                    assert_eq!(
                        req.header(daemon::MEMORY_OPERATOR_CAPABILITY_HEADER),
                        Some(cap_owned.as_str())
                    );
                    assert_eq!(req.header(daemon::DAEMON_API_VERSION_HEADER), Some("2"));
                    json_http_response(&json!({
                        "apiVersion": 2,
                        "dataRoot": expected_root,
                        "needsSetup": !configured_srv.load(Ordering::SeqCst),
                        "appearance": "dark",
                        "setupProviders": [{
                            "id": "openai",
                            "label": "OpenAI",
                            "usesSubscription": false,
                            "defaultBaseUrl": "https://api.openai.com/v1",
                            "defaultModel": "gpt-4o"
                        }]
                    }))
                } else if req.method == "POST" && req.path == "/v1/setup" {
                    let body: Value = serde_json::from_str(&req.body).unwrap();
                    *seen_setup_req_srv.lock().unwrap() = Some(body);
                    configured_srv.store(true, Ordering::SeqCst);
                    json_http_response(&json!({ "saved": true, "restartRequired": false }))
                } else if req.method == "POST" && req.path == "/v1/setup/skip" {
                    let body: Value = serde_json::from_str(&req.body).unwrap();
                    *seen_setup_req_srv.lock().unwrap() = Some(body);
                    configured_srv.store(true, Ordering::SeqCst);
                    json_http_response(&json!({ "saved": true, "restartRequired": false }))
                } else if req.method == "GET" && req.path == "/v1/bootstrap" {
                    json_http_response(&json!({
                        "apiVersion": 2,
                        "dataRoot": expected_root,
                    }))
                } else {
                    "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let addr = addr_rx.recv().unwrap();
        MockSetupServerHandle {
            port: addr.port(),
            seen_setup_req,
            shutdown_tx,
            task,
        }
    }

    #[test]
    fn local_daemon_host_reads_setup_status_and_submits_setup() {
        let dir = std::env::temp_dir().join(format!("miumiu-native-local-host-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = plugin_config::RuntimePaths::resolve(dir.to_str().unwrap());
        paths.bootstrap_directories().unwrap();

        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let cap_path = paths.memory_operator_capability();
        std::fs::write(&cap_path, format!("{cap}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(&paths.pid_file, format!("{}\n", std::process::id())).unwrap();

        let server = start_mock_setup_server(&paths, cap);
        std::fs::write(
            &paths.config,
            json!({ "daemon": { "port": server.port } }).to_string(),
        )
        .unwrap();

        let host = LocalDaemonHost::with_paths(paths);
        let state = host.launch_state().unwrap();
        assert!(state.needs_setup);
        assert_eq!(state.appearance, "dark");
        assert_eq!(state.setup_providers.len(), 1);
        assert_eq!(state.setup_providers[0].id, "openai");

        let resp = host
            .submit_setup(json!({
                "provider": "openai",
                "apiKey": "sk-local-test",
                "baseUrl": "",
                "model": ""
            }))
            .unwrap();
        assert_eq!(resp, json!({ "saved": true, "restartRequired": false }));

        let setup_body = server.seen_setup_req.lock().unwrap().clone().unwrap();
        assert_eq!(setup_body["provider"], "openai");
        assert_eq!(setup_body["apiKey"], "sk-local-test");
        assert_eq!(setup_body["model"], "gpt-4o");
        assert_eq!(setup_body["addCuaMcp"], false);
        assert!(setup_body.get("cuaPath").is_some());

        let conn = host.ensure_daemon().unwrap();
        assert_eq!(conn.memory_operator_capability, cap);

        let _ = server.shutdown_tx.send(());
        tokio_rt().block_on(server.task).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_daemon_host_reads_setup_status_and_skips_setup() {
        let dir = std::env::temp_dir().join(format!("miumiu-native-local-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = plugin_config::RuntimePaths::resolve(dir.to_str().unwrap());
        paths.bootstrap_directories().unwrap();

        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let cap_path = paths.memory_operator_capability();
        std::fs::write(&cap_path, format!("{cap}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(&paths.pid_file, format!("{}\n", std::process::id())).unwrap();

        let server = start_mock_setup_server(&paths, cap);
        std::fs::write(
            &paths.config,
            json!({ "daemon": { "port": server.port } }).to_string(),
        )
        .unwrap();

        let host = LocalDaemonHost::with_paths(paths);
        let state = host.launch_state().unwrap();
        assert!(state.needs_setup);

        let resp = host.skip_setup().unwrap();
        assert_eq!(resp, json!({ "saved": true, "restartRequired": false }));
        assert_eq!(server.seen_setup_req.lock().unwrap().clone(), Some(json!({})));

        let conn = host.ensure_daemon().unwrap();
        assert_eq!(conn.memory_operator_capability, cap);

        let _ = server.shutdown_tx.send(());
        tokio_rt().block_on(server.task).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_daemon_host_setup_works_inside_spawn_blocking_on_tokio_runtime() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "miumiu-native-spawn-blocking-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = plugin_config::RuntimePaths::resolve(dir.to_str().unwrap());
        paths.bootstrap_directories().unwrap();

        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let cap_path = paths.memory_operator_capability();
        std::fs::write(&cap_path, format!("{cap}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(&paths.pid_file, format!("{}\n", std::process::id())).unwrap();

        let server = start_mock_setup_server(&paths, cap);
        std::fs::write(
            &paths.config,
            json!({ "daemon": { "port": server.port } }).to_string(),
        )
        .unwrap();

        install_host(Arc::new(LocalDaemonHost::with_paths(paths)));
        let outcome = tokio_rt().block_on(async {
            tokio_rt()
                .spawn(async move {
                    let launch = tokio::task::spawn_blocking(|| current_host().launch_state())
                        .await
                        .unwrap()?;
                    assert!(launch.needs_setup);
                    let resp = tokio::task::spawn_blocking(|| {
                        current_host().submit_setup(json!({
                            "provider": "openai",
                            "apiKey": "sk-tokio-worker",
                            "baseUrl": "",
                            "model": ""
                        }))
                    })
                    .await
                    .unwrap()?;
                    assert_eq!(resp, json!({ "saved": true, "restartRequired": false }));
                    reset_cached_client();
                    let _client = ensure_client_async().await?;
                    anyhow::Ok(())
                })
                .await
                .unwrap()
        });
        reset_host();
        outcome.unwrap();

        let _ = server.shutdown_tx.send(());
        tokio_rt().block_on(server.task).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_daemon_host_rejects_impostor_without_sending_secrets() {
        let dir = std::env::temp_dir().join(format!("miumiu-native-impostor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = plugin_config::RuntimePaths::resolve(dir.to_str().unwrap());
        paths.bootstrap_directories().unwrap();

        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let cap_path = paths.memory_operator_capability();
        std::fs::write(&cap_path, format!("{cap}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(&paths.pid_file, format!("{}\n", std::process::id())).unwrap();

        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let leaked_secret = Arc::new(AtomicBool::new(false));
        let leaked_secret_srv = leaked_secret.clone();
        let saw_health = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let saw_health_srv = saw_health.clone();

        let server_handle = tokio_rt().spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            addr_tx.send(addr).unwrap();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                if req.header(daemon::MEMORY_OPERATOR_CAPABILITY_HEADER).is_some()
                    || req.header("authorization").is_some()
                    || req.path.starts_with("/v1/setup")
                {
                    leaked_secret_srv.store(true, Ordering::SeqCst);
                }
                if req.method == "GET" && req.path == "/health" {
                    saw_health_srv.fetch_add(1, Ordering::SeqCst);
                }
                let response = json_http_response(&json!({ "status": "setup" }));
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let addr = addr_rx.recv().unwrap();
        std::fs::write(
            &paths.config,
            json!({
                "daemon": { "port": addr.port(), "authToken": "bearer-secret-token" }
            })
            .to_string(),
        )
        .unwrap();

        let host = LocalDaemonHost::with_paths(paths);
        let launch_err = host.launch_state().unwrap_err();
        assert!(
            launch_err.to_string().contains("identity proof"),
            "unexpected launch error: {launch_err}"
        );
        let setup_err = host
            .submit_setup(json!({
                "provider": "openai",
                "apiKey": "sk-must-not-leak",
                "baseUrl": "",
                "model": "gpt-4o"
            }))
            .unwrap_err();
        assert!(
            setup_err.to_string().contains("identity proof"),
            "unexpected setup error: {setup_err}"
        );

        tokio_rt().block_on(server_handle).unwrap();
        assert_eq!(saw_health.load(Ordering::SeqCst), 2);
        assert!(!leaked_secret.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_daemon_host_does_not_follow_redirects_or_leak_headers() {
        let dir = std::env::temp_dir().join(format!("miumiu-native-redirect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = plugin_config::RuntimePaths::resolve(dir.to_str().unwrap());
        paths.bootstrap_directories().unwrap();

        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let cap_path = paths.memory_operator_capability();
        std::fs::write(&cap_path, format!("{cap}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(&paths.pid_file, format!("{}\n", std::process::id())).unwrap();

        let (ports_tx, ports_rx) = std::sync::mpsc::channel();
        let sink_hit = Arc::new(AtomicBool::new(false));
        let sink_hit_srv = sink_hit.clone();
        let (sink_shutdown_tx, mut sink_shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let server_handle = tokio_rt().spawn(async move {
            let sink_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let sink_addr = sink_listener.local_addr().unwrap();
            let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let redirect_addr = redirect_listener.local_addr().unwrap();
            ports_tx.send((redirect_addr.port(), sink_addr.port())).unwrap();

            let sink_task = tokio::spawn(async move {
                tokio::select! {
                    _ = &mut sink_shutdown_rx => {}
                    accepted = sink_listener.accept() => {
                        let (mut socket, _) = accepted.unwrap();
                        let _ = read_http_request(&mut socket).await;
                        sink_hit_srv.store(true, Ordering::SeqCst);
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
                    }
                }
            });

            let (mut socket, _) = redirect_listener.accept().await.unwrap();
            let req = read_http_request(&mut socket).await;
            assert!(req.header(daemon::MEMORY_OPERATOR_CAPABILITY_HEADER).is_none());
            assert!(req.header("authorization").is_none());
            let response = format!(
                "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: http://127.0.0.1:{}/steal\r\nContent-Length: 0\r\n\r\n",
                sink_addr.port()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = sink_shutdown_tx.send(());
            sink_task.await.unwrap();
        });

        let (redirect_port, _sink_port) = ports_rx.recv().unwrap();
        std::fs::write(
            &paths.config,
            json!({
                "daemon": { "port": redirect_port, "authToken": "bearer-secret-token" }
            })
            .to_string(),
        )
        .unwrap();

        let host = LocalDaemonHost::with_paths(paths);
        let err = host.launch_state().unwrap_err();
        assert!(err.to_string().contains("302"), "unexpected error: {err}");

        tokio_rt().block_on(server_handle).unwrap();
        assert!(!sink_hit.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_daemon_binary_handles_explicit_and_target_paths() {
        let dir = std::env::temp_dir().join(format!("miumiu-native-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
        std::fs::create_dir_all(dir.join("target/release")).unwrap();

        let missing = dir.join("missing-miumiu");
        let err = host::resolve_daemon_binary_with(
            Some(missing.to_str().unwrap()),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("MIUMIU_BIN"));

        let dbg = dir.join("target/debug/miumiu");
        std::fs::write(&dbg, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dbg, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let found = host::resolve_daemon_binary_with(
            None,
            Some(Path::new("/tmp/nsh-app-host")),
            None,
            Some(&dir),
            None,
            None,
        )
        .unwrap();
        assert_eq!(found, dbg);

        // NSH host chooses target/debug/miumiu-desktop when newer than target/debug/miumiu
        let dbg_desktop = dir.join("target/debug/miumiu-desktop");
        std::fs::write(&dbg_desktop, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dbg_desktop, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dbg_desktop)
            .unwrap()
            .set_modified(newer)
            .unwrap();
        let found_desktop = host::resolve_daemon_binary_with(
            None,
            Some(Path::new("/tmp/nsh-app-host")),
            None,
            Some(&dir),
            None,
            None,
        )
        .unwrap();
        assert_eq!(found_desktop, dbg_desktop);

        // NSH host picks target/debug/miumiu-desktop when target/debug/miumiu is absent
        std::fs::remove_file(&dbg).unwrap();
        let found_desktop_only = host::resolve_daemon_binary_with(
            None,
            Some(Path::new("/tmp/nsh-app-host")),
            None,
            Some(&dir),
            None,
            None,
        )
        .unwrap();
        assert_eq!(found_desktop_only, dbg_desktop);

        // Self-executable miumiu-desktop or miumiu is chosen over sibling / PATH miumiu
        let app_dir = dir.join("app-bin");
        let path_dir = dir.join("path-bin");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();
        let self_desktop = app_dir.join("miumiu-desktop");
        let sibling_miumiu = app_dir.join("miumiu");
        let path_miumiu = path_dir.join("miumiu");
        let explicit_miumiu = dir.join("explicit-miumiu");
        for bin in [&self_desktop, &sibling_miumiu, &path_miumiu, &explicit_miumiu] {
            std::fs::write(bin, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let found_self_desktop = host::resolve_daemon_binary_with(
            None,
            Some(&self_desktop),
            None,
            Some(&dir),
            Some(path_dir.as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(found_self_desktop, self_desktop);

        let found_self_cli = host::resolve_daemon_binary_with(
            None,
            Some(&sibling_miumiu),
            None,
            Some(&dir),
            Some(path_dir.as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(found_self_cli, sibling_miumiu);

        // MIUMIU_BIN still overrides current_exe
        let found_explicit = host::resolve_daemon_binary_with(
            Some(explicit_miumiu.to_str().unwrap()),
            Some(&self_desktop),
            None,
            Some(&dir),
            Some(path_dir.as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(found_explicit, explicit_miumiu);

        let missing_err = host::resolve_daemon_binary_with(
            None,
            Some(Path::new("/tmp/nsh-app-host")),
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(missing_err.to_string().contains("MIUMIU_BIN"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_exposes_miumiu_native_specifier() {
        let reg = registry();
        assert_eq!(reg.specifier(), Some("miumiu/native"));
    }
}
