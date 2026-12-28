//! NSH TSX native module bridge (`"miumiu/native"`) and host abstractions for MiuMiu desktop.

mod daemon;
mod host;
mod v2;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use anyhow::Context;
pub use daemon::{DaemonConnection, SetupProviderOption};
use daemon::{
    attachments_from_paths, parse_http_method, read_image_data_url, validate_daemon_path,
    DaemonHttpClient,
};
pub use host::LocalDaemonHost;
use nsh_core::element::{file_dialog, open_path as nsh_open_path, reveal_path, set_clipboard_text};
use nsh_core::prelude::*;
pub use plugin_config::DesktopLanguage;
use miumiu_contracts::approval::ApprovalAnswer;
use miumiu_contracts::harness::{HarnessSelection, ReconcileRequest, SessionHarnessUpdate};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchState {
    pub needs_setup: bool,
    pub appearance: String,
    pub language: DesktopLanguage,
    pub data_root: String,
    pub setup_providers: Vec<SetupProviderOption>,
}

/// Platform and daemon operations injected by the host binary (`miumiu`).
/// Kept as a trait so `crates/miumiu-native` stays decoupled from root `miumiu`.
pub trait DaemonHost: Send + Sync + 'static {
    /// Legacy embedders must opt in. Never substitute the user's default root.
    fn client_v2(&self) -> futures::future::BoxFuture<'_, miumiu_client::Result<miumiu_client::Client>> {
        Box::pin(async { Err(miumiu_client::Error::Protocol("host does not support API 3")) })
    }

    fn launch_state(&self) -> anyhow::Result<LaunchState>;
    fn ensure_daemon(&self) -> anyhow::Result<DaemonConnection>;
    fn submit_setup(&self, payload: Value) -> anyhow::Result<Value>;
    fn skip_setup(&self) -> anyhow::Result<Value>;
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
    guard
        .get_or_insert_with(|| Arc::new(LocalDaemonHost::from_env()))
        .clone()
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
    let conn = current_host().ensure_daemon()?;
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
        let _ = tx.send(fut.await.map_err(|e| e.to_string()));
    });
    Later::new(async move {
        match rx.await {
            Ok(res) => res,
            Err(_) => Err("background task cancelled".to_string()),
        }
    })
}

fn spawn_json_later<F>(fut: F) -> Later<String>
where
    F: std::future::Future<Output = anyhow::Result<Value>> + Send + 'static,
{
    spawn_later(async move { Ok(fut.await?.to_string()) })
}

/// Reads a payload the app sends as the miumiu-contracts type it names:
/// one that drifted from it (an unknown field, a value it does not take) is
/// refused before anything reaches the daemon.
fn contract_payload<T: DeserializeOwned>(payload_json: &str, what: &str) -> anyhow::Result<T> {
    serde_json::from_str(payload_json).with_context(|| format!("invalid {what} payload"))
}

fn spawn_blocking_json<T, F>(work: F) -> Later<String>
where
    T: Serialize + Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    spawn_json_later(async move {
        let value = tokio::task::spawn_blocking(work)
            .await
            .map_err(|e| anyhow::anyhow!("join error: {e}"))??;
        serde_json::to_value(value).map_err(Into::into)
    })
}

/// Registers MiuMiu's native bridge (`"miumiu/native"`) for NSH TSX components.
#[native_module("miumiu/native")]
pub fn native(registry: &mut Registry) {
    registry.module::<MiuMiuNative>();
}

/// Native daemon & desktop helpers exposed to MiuMiu TSX (`import { MiuMiuNative } from "miumiu/native"`).
/// API 3 command results are JSON strings. HTTP rejections expose status and revision.
#[module]
pub struct MiuMiuNative;

#[module]
impl MiuMiuNative {
    /// Connect to API 3 and read ControlStatus, including onboarding choices.
    pub fn setup_status() -> Later<String> {
        v2::command(async { v2::client().await?.setup_status().await })
    }

    /// Save a SetupRequest and return SetupResponse with the restart requirement.
    pub fn apply_setup(request_json: String) -> Later<String> {
        v2::request(request_json, |client, body| async move { client.setup(&body).await })
    }

    /// Defer provider setup and return SetupResponse.
    pub fn skip_onboarding() -> Later<String> {
        v2::command(async { v2::client().await?.skip_setup().await })
    }

    /// Read the active route, workspace, projects, sessions and available models as Bootstrap.
    pub fn bootstrap() -> Later<String> {
        v2::command(async { v2::client().await?.bootstrap().await })
    }

    /// Read persisted settings and masked provider details as SettingsSnapshot.
    pub fn settings() -> Later<String> {
        v2::command(async { v2::client().await?.settings().await })
    }

    /// Apply an UpdateSettingsRequest and return UpdateSettingsResponse.
    pub fn update_settings(request_json: String) -> Later<String> {
        v2::request(request_json, |client, body| async move {
            client.update_settings(&body).await
        })
    }

    /// Select the live chat route with ModelRouteRequest. Returns RouteConfig.
    pub fn set_chat_route(request_json: String) -> Later<String> {
        v2::request(request_json, |client, body| async move {
            client.set_chat_route(&body).await
        })
    }

    /// List ModelSummary records, optionally filtered by provider.
    pub fn catalog(provider: Option<String>) -> Later<String> {
        v2::command(async move { v2::client().await?.catalog(provider.as_deref()).await })
    }

    /// Refresh the catalog and return CatalogDiff.
    pub fn refresh_catalog() -> Later<String> {
        v2::command(async { v2::client().await?.refresh_catalog().await })
    }

    /// Compare the local and remote catalogs without applying the diff.
    pub fn diff_catalog() -> Later<String> {
        v2::command(async { v2::client().await?.diff_catalog().await })
    }

    /// Reset the local model catalog.
    pub fn reset_catalog() -> Later<String> {
        v2::command(async { v2::client().await?.reset_catalog().await })
    }

    /// Read projects with their current revisions.
    pub fn list_projects() -> Later<String> {
        v2::command(async { v2::client().await?.projects().await })
    }

    /// Create a Project from CreateProjectRequest.
    pub fn create_project(request_json: String) -> Later<String> {
        v2::request(request_json, |client, body| async move {
            client.create_project(&body).await
        })
    }

    /// Apply PatchProject with its expectedRevision and return the saved Project.
    pub fn update_project(project_id: String, patch_json: String) -> Later<String> {
        v2::request(patch_json, move |client, patch| async move {
            client.update_project(&project_id, &patch).await
        })
    }

    /// Delete the project with Expected JSON {expectedRevision} and return Revision.
    pub fn delete_project(project_id: String, expected_json: String) -> Later<String> {
        v2::request(expected_json, move |client, body: miumiu_client::Expected| async move {
            client.delete_project(&project_id, body.expected_revision).await
        })
    }

    /// Read the saved DesktopLayout including its format and revision.
    pub fn read_layout() -> Later<String> {
        v2::command(async { v2::client().await?.layout().await })
    }

    /// Save PutDesktopLayout against its expectedRevision and return Revision.
    pub fn put_layout(request_json: String) -> Later<String> {
        v2::request(request_json, |client, body| async move {
            client.put_layout(&body).await
        })
    }

    /// Clear the layout with Expected JSON {expectedRevision} and return Revision.
    pub fn delete_layout(expected_json: String) -> Later<String> {
        v2::request(expected_json, |client, body: miumiu_client::Expected| async move {
            client.delete_layout(body.expected_revision).await
        })
    }

    /// List WorkspaceFiles scoped by WorkspaceFilesQuery.
    pub fn workspace_files(query_json: String) -> Later<String> {
        v2::request(query_json, |client, query| async move {
            client.workspace_files(&query).await
        })
    }

    /// List saved external agent profiles, including those awaiting restart.
    pub fn list_profiles() -> Later<String> {
        v2::command(async { v2::client().await?.profiles().await })
    }

    /// Persist a Profile and return SetupResponse with the restart requirement.
    pub fn save_profile(profile_json: String) -> Later<String> {
        v2::request(profile_json, |client, profile| async move {
            client.save_profile(&profile).await
        })
    }

    /// List eligible agents and the modes they support.
    pub fn list_candidates() -> Later<String> {
        v2::command(async { v2::client().await?.candidates().await })
    }

    /// Read a MemoryPage using MemoryQuery filters and pagination.
    pub fn list_memories(query_json: String) -> Later<String> {
        v2::request(query_json, |client, query| async move {
            client.memories(&query).await
        })
    }

    /// Read MemoryDetail with the available evidence for a memory.
    pub fn memory(memory_id: String) -> Later<String> {
        v2::command(async move {
            let id = v2::id(&memory_id)?;
            v2::client().await?.memory(id).await
        })
    }

    /// Save an owner memory using Remember with a unique operation UUID.
    pub fn remember(request_json: String) -> Later<String> {
        v2::request(request_json, |client, body| async move {
            client.remember(&body).await
        })
    }

    /// Apply Revise with operation and expectedRevision and return the saved Memory.
    pub fn revise_memory(memory_id: String, request_json: String) -> Later<String> {
        v2::request_by_id(memory_id, request_json, |client, id, body| async move {
            client.revise(id, &body).await
        })
    }

    /// Apply Forget with operation and expectedRevision and return the retired Memory.
    pub fn forget_memory(memory_id: String, request_json: String) -> Later<String> {
        v2::request_by_id(memory_id, request_json, |client, id, body| async move {
            client.forget(id, &body).await
        })
    }

    /// Clear distilled memories and return the count. Owner entries remain.
    pub fn clear_memory() -> Later<String> {
        v2::command(async { v2::client().await?.clear_memory().await })
    }

    /// List current Session summaries across projects.
    pub fn list_sessions() -> Later<String> {
        v2::command(async { v2::client().await?.sessions().await })
    }

    /// Open or fork at a visible entry using the client's Open contract.
    pub fn open_session(request_json: String) -> Later<String> {
        v2::request(request_json, |client, body| async move { client.open(&body).await })
    }

    /// Read a Session with its frozen head and current turn state.
    pub fn session(session_id: String) -> Later<String> {
        v2::command(async move {
            let id = v2::id(&session_id)?;
            v2::client().await?.session(id).await
        })
    }

    /// Apply Title JSON. Only an explicit null title clears the current title.
    pub fn set_session_title(session_id: String, title_json: String) -> Later<String> {
        v2::request_by_id(session_id, title_json, |client, id, body: miumiu_client::Title| async move {
            client.set_title(id, body.title).await
        })
    }

    /// Read a History page using HistoryQuery with an exclusive before sequence.
    pub fn session_history(session_id: String, query_json: String) -> Later<String> {
        v2::request_by_id(session_id, query_json, |client, id, query| async move {
            client.history(id, &query).await
        })
    }

    /// A single receipt response. Turn progress belongs to watchSession.
    pub fn send_input(session_id: String, input_json: String) -> Later<String> {
        v2::request_by_id(session_id, input_json, |client, id, input| async move {
            client.input(id, &input).await
        })
    }

    /// Withdraw a queued input by its receipt UUID.
    pub fn withdraw_input(session_id: String, receipt_id: String) -> Later<String> {
        v2::command(async move {
            let session = v2::id(&session_id)?;
            let receipt = v2::id(&receipt_id)?;
            v2::client().await?.withdraw(session, receipt).await
        })
    }

    /// Request cancellation of the active turn in this session.
    pub fn stop_turn(session_id: String) -> Later<String> {
        v2::command(async move {
            let id = v2::id(&session_id)?;
            v2::client().await?.stop(id).await
        })
    }

    /// Apply Mode within the current session ceiling.
    pub fn change_mode(session_id: String, mode_json: String) -> Later<String> {
        v2::request_by_id(session_id, mode_json, |client, id, mode| async move {
            client.change_mode(id, &mode).await
        })
    }

    /// Read the Purge preview and confirmation digest for the session tree.
    pub fn preview_purge(session_id: String) -> Later<String> {
        v2::command(async move {
            let id = v2::id(&session_id)?;
            v2::client().await?.preview_purge(id).await
        })
    }

    /// Confirm a purge with the preview digest. A stale digest requires a new preview.
    pub fn purge_session(session_id: String, digest: String) -> Later<String> {
        v2::command(async move {
            let id = v2::id(&session_id)?;
            v2::client().await?.purge(id, digest).await
        })
    }

    /// A JSON string of standard base64, scoped to a visible entry in this session.
    pub fn session_blob(session_id: String, key: String) -> Later<String> {
        v2::command(async move {
            use base64::Engine;
            let id = v2::id(&session_id)?;
            let bytes = v2::client().await?.blob(id, &key).await?;
            Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
        })
    }

    /// Answer by displayed revision, or resolve an uncertain effect with evidence.
    pub fn submit_gate(gate_id: String, command_json: String) -> Later<String> {
        v2::request_by_id(gate_id, command_json, |client, id, body| async move {
            client.gate(id, &body).await
        })
    }

    /// A null cursor requests a snapshot. A non-null cursor is JSON {era, cursor}.
    /// Receives SessionFrame JSON or a terminal stream_error. Stop only unsubscribes.
    pub fn watch_session(
        session_id: String,
        from_json: Option<String>,
        on_event: Callback<String>,
        cx: CallCx<'_>,
    ) -> Stop {
        v2::watch::start(Some(session_id), from_json, on_event, cx)
    }

    /// Same subscription contract as watchSession, delivering InboxFrame JSON.
    pub fn watch_inbox(
        from_json: Option<String>,
        on_event: Callback<String>,
        cx: CallCx<'_>,
    ) -> Stop {
        v2::watch::start(None, from_json, on_event, cx)
    }

    /// Returns `{ needsSetup, appearance, language, dataRoot, setupProviders }` for startup routing.
    pub fn get_launch_state() -> Later<String> {
        spawn_blocking_json(|| current_host().launch_state())
    }

    /// Saves first-run setup configuration and resets any stale daemon client cache.
    pub fn submit_setup(payload_json: String) -> Later<String> {
        reset_cached_client();
        spawn_blocking_json(move || {
            let payload: Value = serde_json::from_str(&payload_json).context("invalid setup JSON")?;
            current_host().submit_setup(payload)
        })
    }

    /// Skips initial model provider setup so the desktop can enter the main workspace immediately.
    pub fn skip_setup() -> Later<String> {
        reset_cached_client();
        spawn_blocking_json(|| current_host().skip_setup())
    }

    /// Starts or connects to the local MiuMiu daemon and returns `{ bootstrap, settings }`.
    pub fn connect_bootstrap() -> Later<String> {
        spawn_json_later(async {
            let client = ensure_client_async().await?;
            let (bootstrap, settings) =
                tokio::try_join!(client.get_json("/v1/bootstrap"), client.get_json("/v1/settings"))?;
            Ok(json!({ "bootstrap": bootstrap, "settings": settings }))
        })
    }

    /// Executes an authenticated JSON request (`GET`/`POST`/`PUT`/`PATCH`/`DELETE`) against a relative daemon path.
    pub fn daemon_request(
        method: String,
        path: String,
        payload_json: Option<String>,
    ) -> Later<String> {
        spawn_json_later(async move {
            let method = parse_http_method(&method)?;
            validate_daemon_path(&path)?;
            let body = payload_json
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()
                .context("invalid daemonRequest JSON payload")?;
            let client = ensure_client_async().await?;
            client.request_json(method, &path, body.as_ref()).await
        })
    }

    /// Loads a paginated session snapshot and computes per-turn file/image artifacts.
    pub fn load_session(session_id: String, workspace_root: String) -> Later<String> {
        spawn_json_later(async move {
            ensure_client_async()
                .await?
                .load_session(&session_id, &workspace_root)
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
                Ok::<_, anyhow::Error>(client.stream_chat(&session_id, payload, ev_tx).await?.to_string())
            }
            .await
            .map_err(|e| e.to_string());
            let _ = res_tx.send(outcome);
        });
        Later::new(async move {
            while let Some(ev) = ev_rx.recv().await {
                on_event.post(ev);
            }
            res_rx
                .await
                .unwrap_or_else(|_| Err("chat stream ended unexpectedly".to_string()))
        })
    }

    /// Cancels the active turn on `session_id`.
    pub fn cancel_turn(session_id: String, request_id: Option<String>) -> Later<String> {
        spawn_json_later(async move {
            ensure_client_async()
                .await?
                .cancel_turn(&session_id, request_id.as_deref())
                .await
        })
    }

    /// Subscribes to daemon runtime SSE events (`GET /v1/events?scope=chat&sessionId=...&harness=true`) until stopped.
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
                        json!({ "type": "stream_error", "message": error.to_string() }).to_string(),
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

    /// Lists everything that waits for the owner (`GET /v1/approvals`) as JSON `ApprovalList`.
    pub fn list_approvals() -> Later<String> {
        spawn_json_later(async { Ok(serde_json::to_value(ensure_client_async().await?.approvals().await?)?) })
    }

    /// Answers the waiting request `id` with an `ApprovalAnswer` (`{decision}`) and
    /// resolves to its `ApprovalResolution`; HTTP 404 once it no longer waits.
    pub fn answer_approval(id: String, answer_json: String) -> Later<String> {
        spawn_json_later(async move {
            let answer: ApprovalAnswer = contract_payload(&answer_json, "approval answer")?;
            let client = ensure_client_async().await?;
            Ok(serde_json::to_value(client.answer_approval(&id, &answer).await?)?)
        })
    }

    /// Changes the session's harness settings with a `SessionHarnessUpdate` (`null` clears a
    /// setting, one left out stays) and resolves to the `SessionHarness` saved.
    pub fn update_session_harness(session_id: String, update_json: String) -> Later<String> {
        spawn_json_later(async move {
            let update: SessionHarnessUpdate = contract_payload(&update_json, "session harness update")?;
            let client = ensure_client_async().await?;
            Ok(serde_json::to_value(client.update_session_harness(&session_id, &update).await?)?)
        })
    }

    /// Resolves to the `RoutingDecision` for a `HarnessSelection`: each harness, the mode it
    /// would run at, and why one cannot run (`POST /v1/harness/candidates`).
    pub fn harness_candidates(selection_json: String) -> Later<String> {
        spawn_json_later(async move {
            let selection: HarnessSelection = contract_payload(&selection_json, "harness selection")?;
            let client = ensure_client_async().await?;
            Ok(serde_json::to_value(client.harness_candidates(&selection).await?)?)
        })
    }

    /// Records the owner's account (`ReconcileRequest`: attempt key, outcome, evidence) of an
    /// attempt that waits for reconciliation; HTTP 404 once it no longer waits, 409 when refused.
    pub fn reconcile_attempt(request_json: String) -> Later<String> {
        spawn_json_later(async move {
            let request: ReconcileRequest = contract_payload(&request_json, "reconciliation")?;
            ensure_client_async().await?.reconcile_attempt(&request).await
        })
    }

    /// Opens the native file picker and returns JSON-encoded `AttachmentRef[]`.
    pub fn pick_files(multiple: bool) -> Later<String> {
        Later::new(async move {
            let paths = if multiple {
                file_dialog().open_files().await?
            } else {
                file_dialog().open_file().await?.into_iter().collect()
            };
            let refs = attachments_from_paths(paths);
            serde_json::to_string(&refs).map_err(|e| e.to_string())
        })
    }

    /// Opens the native folder picker and resolves to the chosen path (or `null` when cancelled).
    pub fn pick_folder() -> Later<Option<String>> {
        Later::new(async move {
            let picked = file_dialog().open_folder().await?;
            Ok::<_, String>(picked.map(|p| p.to_string_lossy().into_owned()))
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
            let _ = set_clipboard_text(text).await;
            Ok::<_, String>(())
        })
    }

    /// Reads a local image (<= 10 MiB) within `workspace_root` into a `data:<mime>;base64,...` URI.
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
pub(crate) mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    pub(crate) struct CapturedRequest {
        pub(crate) method: String,
        pub(crate) path: String,
        head: String,
        body: String,
    }

    impl CapturedRequest {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.head.lines().skip(1).find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case(name).then_some(v.trim())
            })
        }
    }

    pub(crate) async fn read_http_request(socket: &mut tokio::net::TcpStream) -> CapturedRequest {
        let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
        let header_end = loop {
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 {
                return CapturedRequest { method: String::new(), path: String::new(), head: String::new(), body: String::new() };
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = head
            .lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok()))
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 { break; }
            buf.extend_from_slice(&tmp[..n]);
        }
        let mut parts = head.lines().next().unwrap_or("").split_whitespace();
        CapturedRequest {
            method: parts.next().unwrap_or("").to_string(),
            path: parts.next().unwrap_or("").to_string(),
            head,
            body: String::from_utf8_lossy(&buf[header_end..header_end + content_len]).to_string(),
        }
    }

    pub(crate) fn json_http_response(body: &Value, extra_headers: &str) -> String {
        let text = body.to_string();
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\n\r\n{text}", text.len())
    }

    pub(crate) fn setup_host_paths(prefix: &str) -> (PathBuf, plugin_config::RuntimePaths, String) {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = plugin_config::RuntimePaths::resolve(dir.to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef".to_string();
        let cap_path = paths.memory_operator_capability();
        std::fs::write(&cap_path, format!("{cap}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cap_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(&paths.pid_file, format!("{}\n", std::process::id())).unwrap();
        (dir, paths, cap)
    }

    #[cfg(unix)]
    pub(crate) fn spawn_sleep_child(pid_file: Option<&str>) -> std::process::Child {
        use std::process::{Command, Stdio};
        let child = Command::new("/bin/sleep").arg("60").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        if let Some(pf) = pid_file {
            std::fs::write(pf, format!("{}\n", child.id())).unwrap();
        }
        child
    }

    struct MockHost {
        conn: DaemonConnection,
        needs_setup: AtomicBool,
    }

    impl DaemonHost for MockHost {
        fn launch_state(&self) -> anyhow::Result<LaunchState> {
            Ok(LaunchState {
                needs_setup: self.needs_setup.load(Ordering::SeqCst),
                appearance: "system".into(),
                language: DesktopLanguage::System,
                data_root: self.conn.data_root.clone(),
                setup_providers: vec![SetupProviderOption {
                    id: "openai".into(), label: "OpenAI".into(), uses_subscription: false,
                    default_base_url: "https://api.openai.com/v1".into(), default_model: "gpt-4o".into(),
                }],
            })
        }
        fn ensure_daemon(&self) -> anyhow::Result<DaemonConnection> { Ok(self.conn.clone()) }
        fn submit_setup(&self, _: Value) -> anyhow::Result<Value> { self.needs_setup.store(false, Ordering::SeqCst); Ok(json!({ "saved": true, "restartRequired": false })) }
        fn skip_setup(&self) -> anyhow::Result<Value> { self.needs_setup.store(false, Ordering::SeqCst); Ok(json!({ "saved": true, "restartRequired": false })) }
    }

    #[test]
    fn host_attachments_and_daemon_request_guards_work() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("miumiu-native-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (dir, outside) = (base.join("workspace"), base.join("outside"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let (img, pdf, outside_img, outside_svg) = (
            dir.join("map.png"), dir.join("A week in Paris.pdf"), outside.join("secret.png"), outside.join("secret.svg"),
        );
        std::fs::write(&img, [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(&pdf, b"%PDF-1.4").unwrap();
        std::fs::write(&outside_img, [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(&outside_svg, b"<svg/>").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_img, dir.join("escape.png")).unwrap();

        let refs = attachments_from_paths(vec![img.clone(), pdf.clone()]);
        assert_eq!((refs.len(), refs[0].is_image, refs[0].mime_type.as_deref()), (2, true, Some("image/png")));
        assert_eq!((refs[1].is_image, refs[1].mime_type.as_deref()), (false, Some("application/pdf")));

        let ws = dir.to_str().unwrap();
        assert!(read_image_data_url(img.to_str().unwrap(), ws).unwrap().unwrap().starts_with("data:image/png;base64,"));
        for bad in [&pdf, &outside_img, &outside_svg] {
            assert_eq!(read_image_data_url(bad.to_str().unwrap(), ws).unwrap(), None);
        }
        #[cfg(unix)]
        {
            assert_eq!(read_image_data_url(dir.join("escape.png").to_str().unwrap(), ws).unwrap(), None);
            assert!(resolve_confined_open_path("escape.png", ws).is_err());
        }
        assert!(resolve_confined_open_path(img.to_str().unwrap(), ws).is_ok());
        assert!(resolve_confined_open_path(outside_img.to_str().unwrap(), ws).is_err());

        for m in ["HEAD", "get"] { assert!(parse_http_method(m).is_err()); }
        for m in ["GET", "POST", "PUT", "PATCH", "DELETE"] { assert!(parse_http_method(m).is_ok()); }
        for bad in ["v1/projects", "//evil.example/x", "/v1/../secret", "/v1/%2e%2e/secret", "/v1/./secret", "http://127.0.0.1/x", "/v1/x y", "/v1/x\\y", "/v1/x#frag"] {
            assert!(validate_daemon_path(bad).is_err(), "{bad} should fail");
        }
        assert!(validate_daemon_path("/v1/projects?q=1").is_ok());

        let host = Arc::new(MockHost {
            conn: DaemonConnection { base_url: "http://127.0.0.1:1".into(), auth_token: None, memory_operator_capability: "cap-test".into(), data_root: dir.to_string_lossy().into_owned() },
            needs_setup: AtomicBool::new(true),
        });
        install_host(host.clone());
        assert!(host.launch_state().unwrap().needs_setup);
        assert_eq!(host.submit_setup(json!({})).unwrap()["saved"], true);
        assert!(!host.launch_state().unwrap().needs_setup);
        reset_host();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn daemon_http_client_loads_artifacts_streams_sse_and_validates_payloads() {
        let dir = std::env::temp_dir().join(format!("miumiu-native-http-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = dir.join("A week in Paris.pdf");
        std::fs::write(&pdf, b"%PDF-1.4").unwrap();
        let ws = dir.to_string_lossy().into_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let (mut seen_truncate, mut seen_cancel, mut seen_headers_ok, mut payloads) = (false, false, true, Vec::<Value>::new());
            for _ in 0..6 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                if req.header(daemon::MEMORY_OPERATOR_CAPABILITY_HEADER) != Some("cap") || req.header(daemon::DAEMON_API_VERSION_HEADER) != Some("2") {
                    seen_headers_ok = false;
                }
                let resp = match (req.method.as_str(), req.path.as_str()) {
                    ("GET", p) if p.starts_with("/v1/sessions/s1") => json_http_response(&json!({
                        "sessionId": "s1", "tools": [],
                        "conversations": [{ "schemaVersion": 1, "sessionId": "s1", "runId": "r1", "runKind": "chat", "status": "completed", "disposition": "visible", "startedAtTs": 1000, "completedAtTs": 10000, "elapsedMs": 9000, "error": null,
                            "items": [
                                { "itemId": "r1:0", "sequence": 0, "revision": 1, "status": "completed", "startedAtTs": 1000, "completedAtTs": 1000, "content": { "type": "user_message", "text": "Plan Paris" } },
                                { "itemId": "r1:1", "sequence": 1, "revision": 1, "status": "completed", "startedAtTs": 1000, "completedAtTs": 10000, "content": { "type": "assistant_message", "text": "Open [A week in Paris.pdf](A%20week%20in%20Paris.pdf) now." } }
                            ] }]
                    }), ""),
                    ("GET", "/v1/projects") => json_http_response(&json!({ "projects": [{ "id": "p1", "name": "Paris" }] }), ""),
                    ("POST", "/v1/sessions/s1/history") => { seen_truncate = req.body.contains("truncate_from") && req.body.contains("r1"); json_http_response(&json!({ "input": "Plan Paris", "removedMessages": 1 }), "") }
                    ("POST", "/chat") => {
                        payloads.push(serde_json::from_str(&req.body).unwrap());
                        let sse = "event: reasoning\ndata: Thinking...\n\nevent: text_delta\ndata: Updated reply\n\nevent: done\ndata: stop\n\n";
                        format!("HTTP/1.1 200 OK\r\nConnection: close\r\nx-miumiu-request-id: req-xyz\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}", sse.len())
                    }
                    ("POST", "/chat/s1/cancel") => { seen_cancel = true; json_http_response(&json!({ "ok": true }), "") }
                    _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string(),
                };
                socket.write_all(resp.as_bytes()).await.unwrap();
            }
            (seen_truncate, seen_cancel, payloads, seen_headers_ok)
        });

        let client = DaemonHttpClient::new(DaemonConnection {
            base_url: format!("http://{addr}"), auth_token: Some("tok".into()), memory_operator_capability: "cap".into(), data_root: ws.clone(),
        });
        let session = client.load_session("s1", &ws).await.unwrap();
        assert_eq!((session["turns"][0]["artifacts"][0]["name"].as_str(), session["turns"][0]["elapsedMs"].as_u64()), (Some("A week in Paris.pdf"), Some(9000)));
        assert_eq!(client.get_json("/v1/projects").await.unwrap()["projects"][0]["id"], "p1");

        let (tx_send, _rx_send) = mpsc::unbounded_channel();
        client.stream_chat("s1", json!({ "text": "Attach this", "attachments": [{ "path": pdf.to_string_lossy(), "name": "A week in Paris.pdf", "mimeType": "application/pdf", "sizeBytes": 8, "isImage": false }] }), tx_send).await.unwrap();
        client.request_json(reqwest::Method::POST, "/v1/sessions/s1/history", Some(&json!({ "operation": "truncate_from", "runId": "r1" }))).await.unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let res = client.stream_chat("s1", json!({ "text": "Edited Paris" }), tx).await.unwrap();
        assert_eq!(res["requestId"], "req-xyz");
        let types: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).map(|ev| serde_json::from_str::<Value>(&ev).unwrap()["type"].as_str().unwrap().to_string()).collect();
        assert_eq!(types, vec!["request_started", "reasoning", "text_delta", "done"]);
        client.cancel_turn("s1", Some("req-xyz")).await.unwrap();

        let (seen_truncate, seen_cancel, payloads, seen_headers_ok) = server_task.await.unwrap();
        assert!(seen_truncate && seen_cancel && seen_headers_ok && payloads.len() == 2);
        for (idx, expected) in ["Attach this", "Edited Paris"].iter().enumerate() {
            assert!(payloads[idx].get("text").is_none());
            assert_eq!((&payloads[idx]["message"], &payloads[idx]["canonicalMessage"], &payloads[idx]["modelMessage"]), (&json!(expected), &json!(expected), &json!(expected)));
        }
        assert_eq!(payloads[0]["attachments"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The daemon's side of the approval routes in their miumiu-contracts
    /// shapes: the list and the resolution are built from the types, and the
    /// answer the client sends must decode as `ApprovalAnswer` (which refuses
    /// an unknown field). A reply that drifted from its type is refused.
    #[tokio::test]
    async fn daemon_http_client_lists_and_answers_approvals_in_their_contract_shapes() {
        use miumiu_contracts::approval::{ApprovalList, ApprovalResolution, ApprovalSource, ApprovalView};
        use miumiu_contracts::harness::AttemptKey;
        use miumiu_contracts::permission::{ApprovalDecision, RequestKind};

        let waiting = ApprovalList {
            approvals: vec![
                ApprovalView {
                    id: "a1b2c3d4e5f6".into(),
                    root_session_id: "s1".into(),
                    session_id: "s1".into(),
                    description: "shell · cargo test".into(),
                    source: ApprovalSource::Attempt {
                        key: AttemptKey { run_id: "r1".into(), attempt_id: "at1".into(), fence: 1 },
                        approval_id: "call-1".into(),
                        kind: RequestKind::Command,
                        expires_at_ms: 9_000,
                    },
                },
                ApprovalView {
                    id: "0f9e8d7c6b5a".into(),
                    root_session_id: "s2".into(),
                    session_id: "s2".into(),
                    description: "Edit notes".into(),
                    source: ApprovalSource::Attempt {
                        key: AttemptKey { run_id: "r2".into(), attempt_id: "at2".into(), fence: 1 },
                        approval_id: "call-2".into(),
                        kind: RequestKind::FileChange,
                        expires_at_ms: 10_000,
                    },
                },
            ],
        };
        let listed = serde_json::to_value(&waiting).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut answers = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                let reply = match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/v1/approvals") => json_http_response(&listed, ""),
                    ("POST", "/v1/approvals/a1b2c3d4e5f6") => {
                        let answer: ApprovalAnswer = serde_json::from_str(&req.body).unwrap();
                        answers.push(answer.decision);
                        let resolution = ApprovalResolution {
                            id: "a1b2c3d4e5f6".into(),
                            root_session_id: "s1".into(),
                            session_id: "s1".into(),
                            decision: Some(answer.decision),
                        };
                        json_http_response(&serde_json::to_value(resolution).unwrap(), "")
                    }
                    // A resolution without its id: not the contract's shape.
                    ("POST", "/v1/approvals/drifted") => json_http_response(&json!({ "decision": "accept" }), ""),
                    _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string(),
                };
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            answers
        });

        let client = DaemonHttpClient::new(DaemonConnection {
            base_url: format!("http://{addr}"), auth_token: None, memory_operator_capability: "cap".into(), data_root: "/tmp".into(),
        });
        assert_eq!(client.approvals().await.unwrap(), waiting);
        let answer: ApprovalAnswer = contract_payload(r#"{"decision":"acceptForSession"}"#, "approval answer").unwrap();
        let resolved = client.answer_approval("a1b2c3d4e5f6", &answer).await.unwrap();
        assert_eq!((resolved.id.as_str(), resolved.decision), ("a1b2c3d4e5f6", Some(ApprovalDecision::AcceptForSession)));
        let drifted = client.answer_approval("drifted", &answer).await.unwrap_err();
        assert!(drifted.to_string().contains("unexpected daemon reply"), "{drifted:#}");
        assert_eq!(server.await.unwrap(), [ApprovalDecision::AcceptForSession]);

        // What the app may send is the contract's answer, nothing else.
        for bad in [r#"{"decision":"approve"}"#, r#"{"decision":"accept","control_revision":2}"#, "accept"] {
            assert!(contract_payload::<ApprovalAnswer>(bad, "approval answer").is_err(), "{bad}");
        }
    }

    /// The daemon's side of a session's harness settings and the candidates
    /// for them, in their miumiu-contracts shapes: the update keeps a `null`
    /// that clears a setting apart from a setting left out, and the decision
    /// reads back whole.
    #[tokio::test]
    async fn daemon_http_client_changes_session_harness_and_reads_candidates_in_their_contract_shapes() {
        use miumiu_contracts::harness::{
            Candidate, DriverInputKind, DriverModes, DriverTraits, RoutingDecision, SessionHarness, WorkspaceNeed,
        };
        use miumiu_contracts::permission::{EffectiveMode, InteractionMode, RuntimeMode, RuntimeModes};

        let builtin = Candidate {
            driver: "builtin".into(),
            traits: DriverTraits {
                in_process: true,
                observable: false,
                meters_model_calls: true,
                input: DriverInputKind::SessionWindow,
                workspace: WorkspaceNeed::Optional,
                resumes_native_thread: false,
                modes: DriverModes::Runtime(RuntimeModes::of(&[RuntimeMode::ApprovalRequired, RuntimeMode::FullAccess])),
                needs_shell: false,
            },
            mode: EffectiveMode {
                runtime: RuntimeMode::ApprovalRequired,
                interaction: InteractionMode::Default,
                requested: Some(RuntimeMode::Auto),
                fallback: true,
            },
            checkout_revision: None,
            model: None,
            profile: None,
            profile_id: "builtin".into(),
            version: "0.1.0".into(),
            profile_rev: "builtin-v1".into(),
            available: true,
            reason: None,
            detail: None,
            probed_at_ms: 1,
        };
        let decision = RoutingDecision {
            policy_version: 1,
            host: "local".into(),
            advice: None,
            selected: Some("builtin".into()),
            reason: "builtin_default".into(),
            candidates: vec![builtin],
            workspace: None,
            profile_rev: None,
        };
        let decided = serde_json::to_value(&decision).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut updates, mut selections) = (Vec::new(), Vec::new());
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                let reply = match (req.method.as_str(), req.path.as_str()) {
                    ("POST", "/v1/sessions/chat%201/harness") => {
                        let update: SessionHarnessUpdate = serde_json::from_str(&req.body).unwrap();
                        let saved = update.clone().apply(SessionHarness { preference: Some("codex".into()), ..Default::default() });
                        updates.push(update);
                        json_http_response(&serde_json::to_value(saved).unwrap(), "")
                    }
                    ("POST", "/v1/harness/candidates") => {
                        selections.push(serde_json::from_str::<HarnessSelection>(&req.body).unwrap());
                        json_http_response(&decided, "")
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string(),
                };
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            (updates, selections)
        });

        let client = DaemonHttpClient::new(DaemonConnection {
            base_url: format!("http://{addr}"), auth_token: None, memory_operator_capability: "cap".into(), data_root: "/tmp".into(),
        });
        let update: SessionHarnessUpdate =
            contract_payload(r#"{"runtime_mode":"auto","preference":null}"#, "session harness update").unwrap();
        let saved = client.update_session_harness("chat 1", &update).await.unwrap();
        assert_eq!(saved, SessionHarness { preference: None, runtime_mode: Some(RuntimeMode::Auto), interaction_mode: None });
        let selection: HarnessSelection =
            contract_payload(r#"{"preference":null,"runtime_mode":"auto","interaction_mode":null}"#, "harness selection").unwrap();
        let read = client.harness_candidates(&selection).await.unwrap();
        assert_eq!(serde_json::to_value(read).unwrap(), serde_json::to_value(&decision).unwrap());

        let (updates, selections) = server.await.unwrap();
        // A `null` reaches the daemon as a clear, a setting left out not at all.
        assert_eq!(serde_json::to_value(&updates[0]).unwrap(), json!({ "preference": null, "runtime_mode": "auto" }));
        assert_eq!(selections[0].runtime_mode, Some(RuntimeMode::Auto));
        for bad in [r#"{"profile":"codex"}"#, r#"{"runtime_mode":"read-only"}"#] {
            assert!(contract_payload::<SessionHarnessUpdate>(bad, "session harness update").is_err(), "{bad}");
        }
        assert!(contract_payload::<HarnessSelection>(r#"{"read_only":true}"#, "harness selection").is_err());
    }

    /// The owner's reconciliation reaches the daemon as a `ReconcileRequest`,
    /// which names no actor (the daemon records the owner); a refusal comes
    /// back with its status and reason.
    #[tokio::test]
    async fn daemon_http_client_sends_a_reconciliation_in_its_contract_shape() {
        use miumiu_contracts::harness::{AttemptKey, ReconcileOutcome};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/v1/harness/attempts/reconcile"));
                let request: ReconcileRequest = serde_json::from_str(&req.body).unwrap();
                let reply = if request.outcome == ReconcileOutcome::Settled {
                    let body = json!({ "error": "the attempt has no answer to keep, so it cannot be reconciled as settled" }).to_string();
                    format!("HTTP/1.1 409 Conflict\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                } else {
                    json_http_response(&json!({ "key": request.key, "phase": request.outcome }), "")
                };
                requests.push(request);
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });

        let client = DaemonHttpClient::new(DaemonConnection {
            base_url: format!("http://{addr}"), auth_token: None, memory_operator_capability: "cap".into(), data_root: "/tmp".into(),
        });
        let key = json!({ "run_id": "r1", "attempt_id": "a1", "fence": 2 });
        let send = |outcome: &str| {
            contract_payload::<ReconcileRequest>(&json!({ "key": key, "outcome": outcome, "evidence": "checked the file" }).to_string(), "reconciliation").unwrap()
        };
        let refused = client.reconcile_attempt(&send("settled")).await.unwrap_err();
        assert_eq!(refused.to_string(), "HTTP 409: the attempt has no answer to keep, so it cannot be reconciled as settled");
        assert_eq!(client.reconcile_attempt(&send("failed")).await.unwrap()["phase"], "failed");
        let requests = server.await.unwrap();
        assert_eq!(requests[1].key, AttemptKey { run_id: "r1".into(), attempt_id: "a1".into(), fence: 2 });

        let with_actor = json!({ "key": key, "outcome": "failed", "evidence": "x", "actor": "owner" }).to_string();
        assert!(contract_payload::<ReconcileRequest>(&with_actor, "reconciliation").is_err());
    }

    fn start_mock_setup_server(paths: &plugin_config::RuntimePaths, cap: &str) -> (u16, Arc<Mutex<Option<Value>>>, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (expected_root, cap_owned) = (paths.root.clone(), cap.to_string());
        let (configured, seen_setup_req) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None::<Value>)));
        let (configured_srv, seen_srv) = (configured.clone(), seen_setup_req.clone());
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let task = tokio_rt().spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap().port()).unwrap();
            loop {
                let mut socket = tokio::select! { _ = &mut shutdown_rx => break, acc = listener.accept() => acc.unwrap().0 };
                let req = read_http_request(&mut socket).await;
                let response = match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/health") => {
                        let st = if configured_srv.load(Ordering::SeqCst) { "ok" } else { "setup" };
                        let proof_hdr = req.header(miumiu_contracts::daemon::DAEMON_HEALTH_NONCE_HEADER).map(|nonce| {
                            let proof = miumiu_contracts::daemon::daemon_identity_proof(&cap_owned, daemon::DAEMON_API_VERSION, &expected_root, nonce);
                            format!("{}: {proof}\r\n", miumiu_contracts::daemon::DAEMON_IDENTITY_PROOF_HEADER)
                        }).unwrap_or_default();
                        json_http_response(&json!({ "status": st }), &proof_hdr)
                    }
                    ("GET", "/v1/setup/status") => {
                        assert_eq!((req.header(daemon::MEMORY_OPERATOR_CAPABILITY_HEADER), req.header(daemon::DAEMON_API_VERSION_HEADER)), (Some(cap_owned.as_str()), Some("2")));
                        json_http_response(&json!({
                            "apiVersion": 2, "dataRoot": expected_root, "needsSetup": !configured_srv.load(Ordering::SeqCst), "appearance": "dark", "language": "zh",
                            "setupProviders": [{ "id": "openai", "label": "OpenAI", "usesSubscription": false, "defaultBaseUrl": "https://api.openai.com/v1", "defaultModel": "gpt-4o" }]
                        }), "")
                    }
                    ("POST", "/v1/setup" | "/v1/setup/skip") => {
                        *seen_srv.lock().unwrap() = Some(serde_json::from_str(&req.body).unwrap());
                        configured_srv.store(true, Ordering::SeqCst);
                        json_http_response(&json!({ "saved": true, "restartRequired": false }), "")
                    }
                    ("GET", "/v1/bootstrap") => json_http_response(&json!({ "apiVersion": 2, "dataRoot": expected_root }), ""),
                    _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string(),
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (addr_rx.recv().unwrap(), seen_setup_req, shutdown_tx, task)
    }

    #[test]
    fn local_daemon_host_setup_and_skip_work_with_spawn_blocking() {
        let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (dir1, paths1, cap1) = setup_host_paths("miumiu-native-local-host");
        let (port1, seen1, tx1, task1) = start_mock_setup_server(&paths1, &cap1);
        std::fs::write(&paths1.config, json!({ "daemon": { "port": port1 } }).to_string()).unwrap();

        install_host(Arc::new(LocalDaemonHost::with_paths(paths1)));
        let setup_res = tokio_rt().block_on(tokio_rt().spawn(async move {
            let st = tokio::task::spawn_blocking(|| current_host().launch_state()).await.unwrap()?;
            assert!(st.needs_setup && st.appearance == "dark" && st.language == DesktopLanguage::Zh && st.setup_providers[0].id == "openai");
            let resp = tokio::task::spawn_blocking(|| current_host().submit_setup(json!({ "provider": "openai", "apiKey": "sk-local-test", "baseUrl": "", "model": "" }))).await.unwrap()?;
            assert_eq!(resp, json!({ "saved": true, "restartRequired": false }));
            reset_cached_client();
            let _client = ensure_client_async().await?;
            anyhow::Ok(())
        })).unwrap();
        reset_host();
        setup_res.unwrap();
        let seen = seen1.lock().unwrap().clone().unwrap();
        assert_eq!((seen["provider"].as_str(), seen["apiKey"].as_str(), seen["model"].as_str(), seen["addCuaMcp"].as_bool()), (Some("openai"), Some("sk-local-test"), Some("gpt-4o"), Some(false)));
        assert!(seen.get("cuaPath").is_some());
        let _ = tx1.send(());
        tokio_rt().block_on(task1).unwrap();
        let _ = std::fs::remove_dir_all(&dir1);

        let (dir2, paths2, cap2) = setup_host_paths("miumiu-native-local-skip");
        let (port2, seen2, tx2, task2) = start_mock_setup_server(&paths2, &cap2);
        std::fs::write(&paths2.config, json!({ "daemon": { "port": port2 } }).to_string()).unwrap();
        let host2 = LocalDaemonHost::with_paths(paths2);
        assert!(host2.launch_state().unwrap().needs_setup);
        assert_eq!(host2.skip_setup().unwrap(), json!({ "saved": true, "restartRequired": false }));
        assert_eq!(seen2.lock().unwrap().clone(), Some(json!({})));
        assert_eq!(host2.ensure_daemon().unwrap().memory_operator_capability, cap2);
        let _ = tx2.send(());
        tokio_rt().block_on(task2).unwrap();
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn local_daemon_host_rejects_impostor_and_redirects_without_leaking_secrets() {
        let (dir1, paths1, _) = setup_host_paths("miumiu-native-impostor");
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (leaked, saw_health) = (Arc::new(AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let (leaked_srv, saw_srv) = (leaked.clone(), saw_health.clone());
        let h1 = tokio_rt().spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap().port()).unwrap();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                if req.header(daemon::MEMORY_OPERATOR_CAPABILITY_HEADER).is_some() || req.header("authorization").is_some() || req.path.starts_with("/v1/setup") {
                    leaked_srv.store(true, Ordering::SeqCst);
                }
                if req.method == "GET" && req.path == "/health" { saw_srv.fetch_add(1, Ordering::SeqCst); }
                socket.write_all(json_http_response(&json!({ "status": "setup" }), "").as_bytes()).await.unwrap();
            }
        });
        std::fs::write(&paths1.config, json!({ "daemon": { "port": addr_rx.recv().unwrap(), "authToken": "bearer-secret-token" } }).to_string()).unwrap();
        let host1 = LocalDaemonHost::with_paths(paths1);
        assert!(host1.launch_state().unwrap_err().to_string().contains("identity proof"));
        assert!(host1.submit_setup(json!({ "provider": "openai", "apiKey": "sk-must-not-leak", "model": "gpt-4o" })).unwrap_err().to_string().contains("identity proof"));
        tokio_rt().block_on(h1).unwrap();
        assert_eq!((saw_health.load(Ordering::SeqCst), leaked.load(Ordering::SeqCst)), (2, false));
        let _ = std::fs::remove_dir_all(&dir1);

        let (dir2, paths2, _) = setup_host_paths("miumiu-native-redirect");
        let (ports_tx, ports_rx) = std::sync::mpsc::channel();
        let sink_hit = Arc::new(AtomicBool::new(false));
        let sink_hit_srv = sink_hit.clone();
        let (sink_tx, mut sink_rx) = tokio::sync::oneshot::channel::<()>();
        let h2 = tokio_rt().spawn(async move {
            let (sink, redirect) = (TcpListener::bind("127.0.0.1:0").await.unwrap(), TcpListener::bind("127.0.0.1:0").await.unwrap());
            let (rp, sp) = (redirect.local_addr().unwrap().port(), sink.local_addr().unwrap().port());
            ports_tx.send(rp).unwrap();
            let sink_task = tokio::spawn(async move {
                tokio::select! { _ = &mut sink_rx => {} acc = sink.accept() => { let _ = read_http_request(&mut acc.unwrap().0).await; sink_hit_srv.store(true, Ordering::SeqCst); } }
            });
            let (mut s, _) = redirect.accept().await.unwrap();
            let req = read_http_request(&mut s).await;
            assert!(req.header(daemon::MEMORY_OPERATOR_CAPABILITY_HEADER).is_none() && req.header("authorization").is_none());
            let resp = format!("HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: http://127.0.0.1:{sp}/steal\r\nContent-Length: 0\r\n\r\n");
            s.write_all(resp.as_bytes()).await.unwrap();
            let _ = sink_tx.send(());
            sink_task.await.unwrap();
        });
        std::fs::write(&paths2.config, json!({ "daemon": { "port": ports_rx.recv().unwrap(), "authToken": "bearer-secret-token" } }).to_string()).unwrap();
        assert!(LocalDaemonHost::with_paths(paths2).launch_state().unwrap_err().to_string().contains("302"));
        tokio_rt().block_on(h2).unwrap();
        assert!(!sink_hit.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn resolve_daemon_binary_handles_explicit_and_target_paths() {
        let dir = std::env::temp_dir().join(format!("miumiu-native-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write_exec = |p: &Path| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        };
        let (dbg, dbg_desktop) = (dir.join("target/debug/miumiu"), dir.join("target/debug/miumiu-desktop"));
        write_exec(&dbg);
        let missing = dir.join("missing");
        assert!(host::resolve_daemon_binary_with(Some(missing.to_str().unwrap()), None, None, None, None, None).unwrap_err().to_string().contains("MIUMIU_BIN"));
        assert_eq!(host::resolve_daemon_binary_with(None, Some(Path::new("/tmp/nsh-app-host")), None, Some(&dir), None, None).unwrap(), dbg);

        write_exec(&dbg_desktop);
        std::fs::OpenOptions::new().write(true).open(&dbg_desktop).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(host::resolve_daemon_binary_with(None, Some(Path::new("/tmp/nsh-app-host")), None, Some(&dir), None, None).unwrap(), dbg_desktop);
        std::fs::remove_file(&dbg).unwrap();
        assert_eq!(host::resolve_daemon_binary_with(None, Some(Path::new("/tmp/nsh-app-host")), None, Some(&dir), None, None).unwrap(), dbg_desktop);

        let (self_desktop, sibling_miumiu, path_miumiu, explicit_miumiu) = (
            dir.join("app-bin/miumiu-desktop"), dir.join("app-bin/miumiu"), dir.join("path-bin/miumiu"), dir.join("explicit-miumiu"),
        );
        for p in [&self_desktop, &sibling_miumiu, &path_miumiu, &explicit_miumiu] { write_exec(p); }
        let path_bin = dir.join("path-bin");
        assert_eq!(host::resolve_daemon_binary_with(None, Some(&self_desktop), None, Some(&dir), Some(path_bin.as_os_str()), None).unwrap(), self_desktop);
        assert_eq!(host::resolve_daemon_binary_with(None, Some(&sibling_miumiu), None, Some(&dir), Some(path_bin.as_os_str()), None).unwrap(), sibling_miumiu);
        assert_eq!(host::resolve_daemon_binary_with(Some(explicit_miumiu.to_str().unwrap()), Some(&self_desktop), None, Some(&dir), Some(path_bin.as_os_str()), None).unwrap(), explicit_miumiu);
        assert!(host::resolve_daemon_binary_with(None, Some(Path::new("/tmp/nsh-app-host")), None, None, None, None).unwrap_err().to_string().contains("MIUMIU_BIN"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
