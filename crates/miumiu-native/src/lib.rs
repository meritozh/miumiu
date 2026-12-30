//! NSH desktop bindings for the private RPC client and local file dialogs.

mod files;
mod host;
#[cfg(target_os = "macos")]
mod power;
mod rpc;

use files::{attachments_from_paths, read_image_data_url, resolve_confined_open_path};
pub use host::LocalDaemonHost;
use nsh_core::element::{file_dialog, open_path as nsh_open_path, reveal_path, set_clipboard_text};
use nsh_core::prelude::*;
use std::sync::{Arc, OnceLock, RwLock};

static HOST: RwLock<Option<Arc<LocalDaemonHost>>> = RwLock::new(None);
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

/// Bind subsequent calls to an explicit desktop installation.
pub fn install_host(host: Arc<LocalDaemonHost>) {
    *HOST.write().unwrap_or_else(|e| e.into_inner()) = Some(host);
}

/// Return to environment-based discovery on the next call.
pub fn reset_host() {
    *HOST.write().unwrap_or_else(|e| e.into_inner()) = None;
}

fn current_host() -> Arc<LocalDaemonHost> {
    if let Some(host) = HOST.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return host;
    }
    let mut guard = HOST.write().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(|| Arc::new(LocalDaemonHost::from_env()))
        .clone()
}

/// Registers MiuMiu's native bridge (`"miumiu/native"`) for NSH TSX components.
#[native_module("miumiu/native")]
pub fn native(registry: &mut Registry) {
    registry.module::<MiuMiuNative>();
}

/// Native core & desktop helpers exposed to MiuMiu TSX (`import { MiuMiuNative } from "miumiu/native"`).
/// Command results are JSON strings. RPC rejections expose code and revision.
#[module]
pub struct MiuMiuNative;

#[module]
impl MiuMiuNative {
    /// Hold a single idle-sleep assertion until stopped or disposed.
    #[cfg(target_os = "macos")]
    pub fn keep_awake(reason: String) -> Result<Stop, String> {
        let guard = power::Awake::new(&reason)?;
        Ok(Stop::new(move || drop(guard)))
    }

    /// Start once and return the current generation and phase.
    pub fn core_status() -> Later<String> {
        rpc::json(async { current_host().start(false).await })
    }

    /// Observe the initial state and subsequent transitions until stopped.
    pub fn watch_core(on_event: Callback<String>, cx: CallCx<'_>) -> Stop {
        let host = current_host();
        rpc::watch::listen_until_stopped(cx, async move {
            use futures::StreamExt;
            let mut statuses = std::pin::pin!(host.statuses());
            while let Some(status) = statuses.next().await {
                on_event
                    .call_async(serde_json::to_string(&status).map_err(|e| e.to_string())?)
                    .await?;
            }
            Ok(())
        })
    }

    /// Drain and reap this generation before launching the next one.
    pub fn restart_core() -> Later<String> {
        rpc::json(async { current_host().start(true).await })
    }

    /// Resolve only after shutdown or reject at the native deadline.
    pub fn shutdown_core() -> Later<String> {
        rpc::json(async { current_host().shutdown().await })
    }

    /// Only invoked after explicit confirmation in Recovery.
    pub fn reset_state() -> Later<String> {
        rpc::json(async { current_host().reset().await })
    }

    /// Read ControlStatus without contacting the gateway.
    pub fn setup_status() -> Later<String> {
        rpc::command(|client| async move { client.setup_status().await })
    }

    /// Save a SetupRequest and return SetupResponse with the restart requirement.
    pub fn apply_setup(request_json: String) -> Later<String> {
        rpc::configure(Some(request_json))
    }

    /// Defer Magpie setup and return SetupResponse.
    pub fn skip_onboarding() -> Later<String> {
        rpc::configure(None)
    }

    /// Read the active route, workspace, projects, sessions and available models as Bootstrap.
    pub fn bootstrap() -> Later<String> {
        rpc::command(|client| async move { client.bootstrap().await })
    }

    /// Read persisted settings and masked Magpie details as SettingsSnapshot.
    pub fn settings() -> Later<String> {
        rpc::command(|client| async move { client.settings().await })
    }

    /// Apply an UpdateSettingsRequest and return UpdateSettingsResponse.
    pub fn update_settings(request_json: String) -> Later<String> {
        rpc::request(request_json, |client, body| async move {
            client.update_settings(&body).await
        })
    }

    /// Discover models using an unsaved Magpie override.
    pub fn probe_magpie(request_json: String) -> Later<String> {
        rpc::request(request_json, |client, body| async move {
            client.probe_magpie(&body).await
        })
    }

    /// Publish the current gateway status and available models.
    pub fn refresh_models() -> Later<String> {
        rpc::command(|client| async move { client.refresh_models().await })
    }

    /// Read projects with their current revisions.
    pub fn list_projects() -> Later<String> {
        rpc::command(|client| async move { client.projects().await })
    }

    /// Create a Project from CreateProjectRequest.
    pub fn create_project(request_json: String) -> Later<String> {
        rpc::request(request_json, |client, body| async move {
            client.create_project(&body).await
        })
    }

    /// Apply PatchProject with its expectedRevision and return the saved Project.
    pub fn update_project(project_id: String, patch_json: String) -> Later<String> {
        rpc::request(patch_json, move |client, patch| async move {
            client.update_project(&project_id, &patch).await
        })
    }

    /// Delete the project with Expected JSON {expectedRevision} and return Revision.
    pub fn delete_project(project_id: String, expected_json: String) -> Later<String> {
        rpc::request(
            expected_json,
            move |client, body: miumiu_client::Expected| async move {
                client
                    .delete_project(&project_id, body.expected_revision)
                    .await
            },
        )
    }

    /// Read the saved DesktopLayout including its format and revision.
    pub fn read_layout() -> Later<String> {
        rpc::command(|client| async move { client.layout().await })
    }

    /// Save PutDesktopLayout against its expectedRevision and return Revision.
    pub fn put_layout(request_json: String) -> Later<String> {
        rpc::request(request_json, |client, body| async move {
            client.put_layout(&body).await
        })
    }

    /// Clear the layout with Expected JSON {expectedRevision} and return Revision.
    pub fn delete_layout(expected_json: String) -> Later<String> {
        rpc::request(
            expected_json,
            |client, body: miumiu_client::Expected| async move {
                client.delete_layout(body.expected_revision).await
            },
        )
    }

    /// Search local session titles and Owner-visible text.
    pub fn search_sessions(query_json: String) -> Later<String> {
        rpc::request(query_json, |client, query| async move {
            client.search_sessions(&query).await
        })
    }

    /// List WorkspaceFiles scoped by WorkspaceFilesQuery.
    pub fn workspace_files(query_json: String) -> Later<String> {
        rpc::request(query_json, |client, query| async move {
            client.workspace_files(&query).await
        })
    }

    /// List saved external agent profiles, including those awaiting restart.
    pub fn list_profiles() -> Later<String> {
        rpc::command(|client| async move { client.profiles().await })
    }

    /// Persist a Profile and return SetupResponse with the restart requirement.
    pub fn save_profile(profile_json: String) -> Later<String> {
        rpc::request(profile_json, |client, profile| async move {
            client.save_profile(&profile).await
        })
    }

    /// List eligible agents and the modes they support.
    pub fn list_candidates() -> Later<String> {
        rpc::command(|client| async move { client.candidates().await })
    }

    /// Read a MemoryPage using MemoryQuery filters and pagination.
    pub fn list_memories(query_json: String) -> Later<String> {
        rpc::request(query_json, |client, query| async move {
            client.memories(&query).await
        })
    }

    /// Read MemoryDetail with the available evidence for a memory.
    pub fn memory(memory_id: String) -> Later<String> {
        rpc::command(move |client| async move {
            let id = rpc::id(&memory_id)?;
            client.memory(id).await
        })
    }

    /// Save an owner memory using Remember with a unique operation UUID.
    pub fn remember(request_json: String) -> Later<String> {
        rpc::request(request_json, |client, body| async move {
            client.remember(&body).await
        })
    }

    /// Confirm the displayed proposal, optionally replacing its text.
    pub fn confirm_memory(memory_id: String, request_json: String) -> Later<String> {
        rpc::request_by_id(memory_id, request_json, |client, id, body| async move {
            client.confirm_memory(id, &body).await
        })
    }

    /// Restore the members of a confirmed merge.
    pub fn undo_merge(memory_id: String, request_json: String) -> Later<String> {
        rpc::request_by_id(memory_id, request_json, |client, id, body| async move {
            client.undo_merge(id, &body).await
        })
    }

    /// Apply Revise with operation and expectedRevision and return the saved Memory.
    pub fn revise_memory(memory_id: String, request_json: String) -> Later<String> {
        rpc::request_by_id(memory_id, request_json, |client, id, body| async move {
            client.revise(id, &body).await
        })
    }

    /// Apply Forget with operation and expectedRevision and return the retired Memory.
    pub fn forget_memory(memory_id: String, request_json: String) -> Later<String> {
        rpc::request_by_id(memory_id, request_json, |client, id, body| async move {
            client.forget(id, &body).await
        })
    }

    /// Clear distilled memories and return the count. Owner entries remain.
    pub fn clear_memory() -> Later<String> {
        rpc::command(|client| async move { client.clear_memory().await })
    }

    /// List current Session summaries across projects.
    pub fn list_sessions() -> Later<String> {
        rpc::command(|client| async move { client.sessions().await })
    }

    /// Open or fork at a visible entry using the client's Open contract.
    pub fn open_session(request_json: String) -> Later<String> {
        rpc::request(request_json, |client, body| async move {
            client.open(&body).await
        })
    }

    /// Read a Session with its frozen head and current turn state.
    pub fn session(session_id: String) -> Later<String> {
        rpc::command(move |client| async move {
            let id = rpc::id(&session_id)?;
            client.session(id).await
        })
    }

    /// Inspect frozen session grants and current tool availability.
    pub fn session_capabilities(session_id: String) -> Later<String> {
        rpc::command(move |client| async move {
            let id = miumiu_client::rpc::SessionId(rpc::id(&session_id)?);
            client.session_capabilities(id).await
        })
    }

    /// Apply Title JSON. Only an explicit null title clears the current title.
    pub fn set_session_title(session_id: String, title_json: String) -> Later<String> {
        rpc::request_by_id(
            session_id,
            title_json,
            |client, id, body: miumiu_client::Title| async move {
                client.set_title(id, body.title).await
            },
        )
    }

    /// Read a History page using HistoryQuery with an exclusive before sequence.
    pub fn session_history(session_id: String, query_json: String) -> Later<String> {
        rpc::request_by_id(session_id, query_json, |client, id, query| async move {
            client.history(id, &query).await
        })
    }

    /// A single receipt response. Turn progress belongs to watchSession.
    pub fn send_input(session_id: String, input_json: String) -> Later<String> {
        rpc::request_by_id(session_id, input_json, |client, id, input| async move {
            client.input(id, rpc::input(input)?).await
        })
    }

    /// Withdraw a queued input by its receipt UUID.
    pub fn withdraw_input(session_id: String, receipt_id: String) -> Later<String> {
        rpc::command(move |client| async move {
            let session = rpc::id(&session_id)?;
            let receipt = rpc::id(&receipt_id)?;
            client.withdraw(session, receipt).await
        })
    }

    /// Request cancellation of the active turn in this session.
    pub fn stop_turn(session_id: String) -> Later<String> {
        rpc::command(move |client| async move {
            let id = rpc::id(&session_id)?;
            client.stop(id).await
        })
    }

    /// Apply Mode within the current session ceiling.
    pub fn change_mode(session_id: String, mode_json: String) -> Later<String> {
        rpc::request_by_id(session_id, mode_json, |client, id, mode| async move {
            client.change_mode(id, &mode).await
        })
    }

    /// Set or clear an external agent preference for subsequent turns.
    pub fn set_agent_option(session_id: String, change_json: String) -> Later<String> {
        rpc::request_by_id(session_id, change_json, |client, id, change| async move {
            client.set_agent_option(id, &change).await
        })
    }

    /// Read the Purge preview and confirmation digest for the session tree.
    pub fn preview_purge(session_id: String) -> Later<String> {
        rpc::command(move |client| async move {
            let id = rpc::id(&session_id)?;
            client.preview_purge(id).await
        })
    }

    /// Confirm a purge with the preview digest. A stale digest requires a new preview.
    pub fn purge_session(session_id: String, digest: String) -> Later<String> {
        rpc::command(move |client| async move {
            let id = rpc::id(&session_id)?;
            client.purge(id, digest).await
        })
    }

    /// A JSON string of standard base64, scoped to a visible entry in this session.
    pub fn session_blob(session_id: String, key: String) -> Later<String> {
        rpc::command(move |client| async move {
            use base64::Engine;
            let id = rpc::id(&session_id)?;
            let bytes = client.blob(id, &key).await?;
            Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
        })
    }

    /// Answer by displayed revision, or resolve an uncertain effect with evidence.
    pub fn submit_gate(gate_id: String, command_json: String) -> Later<String> {
        rpc::request_by_id(gate_id, command_json, |client, id, body| async move {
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
        rpc::watch::start(Some(session_id), from_json, on_event, cx)
    }

    /// Same subscription contract as watchSession, delivering InboxFrame JSON.
    pub fn watch_inbox(
        from_json: Option<String>,
        on_event: Callback<String>,
        cx: CallCx<'_>,
    ) -> Stop {
        rpc::watch::start(None, from_json, on_event, cx)
    }

    /// Capture selected images within the remaining input budget. The
    /// caller supplies only the byte count of previously selected images.
    pub fn pick_files(multiple: bool, selected_image_bytes: u32) -> Later<String> {
        Later::new(async move {
            let paths = if multiple {
                file_dialog().open_files().await?
            } else {
                file_dialog().open_file().await?.into_iter().collect()
            };
            tokio_rt()
                .spawn_blocking(move || {
                    let refs = attachments_from_paths(paths, selected_image_bytes)?;
                    Ok::<_, anyhow::Error>(serde_json::to_string(&refs)?)
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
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
        let task = tokio_rt().spawn_blocking(move || read_image_data_url(&path, &workspace_root));
        Later::new(async move {
            task.await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
        })
    }
}
