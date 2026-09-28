use std::sync::mpsc::{self as std_mpsc, Receiver as StdReceiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, Instant as TokioInstant};

use crate::daemon::client::DaemonClient;
use crate::memory::paths::RuntimePaths;
use crate::runtime::context::ContextReadRequest;
use crate::transport::tui::state::AppEvent;
use crate::transport::tui::state::ChatTuiApp;

use super::snapshot::{
    model_route_from_app, ChatSnapshot, ConnectionPhase, ContextItemView, ContextLayer,
    ContextView, DesktopConnection, DesktopMemory, GuiExtras, MemoryRecordView,
};

const STREAM_FRAME_INTERVAL: Duration = Duration::from_millis(120);

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum DesktopCommand {
    Submit,
    SetInput {
        text: String,
        cursor: usize,
    },
    Abort,
    TogglePanel,
    ToggleThinking,
    ToggleOperations,
    OpenSessions,
    #[allow(
        dead_code,
        reason = "Retains session command parity for desktop adapters"
    )]
    CloseSessions,
    NewSession,
    SelectSession(String),
    #[allow(
        dead_code,
        reason = "Retains session command parity for desktop adapters"
    )]
    SessionQuery(String),
    #[allow(
        dead_code,
        reason = "Retains session command parity for desktop adapters"
    )]
    SessionNext,
    #[allow(
        dead_code,
        reason = "Retains session command parity for desktop adapters"
    )]
    SessionPrev,
    #[allow(
        dead_code,
        reason = "Retains session command parity for desktop adapters"
    )]
    SessionActivate,
    SlashNext,
    SlashPrev,
    ConfirmSlash,
    FileNext,
    FilePrev,
    ConfirmFile,
    Escape,
    Interrupt,
    ConfirmArmed,
    #[allow(
        dead_code,
        reason = "Retains the explicit confirmation cancellation command"
    )]
    DisarmConfirmations,
    ToggleBlock(String),
    InspectBlock(String),
    #[allow(dead_code, reason = "Retains detail navigation for desktop adapters")]
    CloseDetail,
    #[allow(dead_code, reason = "Retains detail navigation for desktop adapters")]
    ScrollDetail(i32),
    SelectBlock(String),
    HistoryPrev,
    HistoryNext,
    RunSlash(String),
    Shutdown,
    RefreshContext,
    RefreshMemory,
    RefreshModelRoute,
    RetryConnection,
    SelectModelRoute {
        provider: String,
        model: String,
    },
}

/// Async refresh results. Long daemon calls run on spawned tasks so the main
/// select! loop never blocks on I/O; each result carries the session it was
/// issued against so stale results are dropped after a session switch.
enum RefreshOutcome {
    Context {
        session: String,
        result: Box<Result<ContextView, String>>,
    },
    Memory {
        session: String,
        result: Result<DesktopMemory, String>,
    },
}

#[derive(Clone)]
pub(crate) struct EngineHandle {
    commands: mpsc::UnboundedSender<DesktopCommand>,
    snapshots: SnapshotBus,
}

#[derive(Clone)]
struct SnapshotBus {
    latest: Arc<std::sync::Mutex<Arc<ChatSnapshot>>>,
    notify: SyncSender<()>,
}

impl SnapshotBus {
    fn pair(initial: Arc<ChatSnapshot>) -> (Self, StdReceiver<()>) {
        let (notify, rx) = std_mpsc::sync_channel(1);
        (
            Self {
                latest: Arc::new(std::sync::Mutex::new(initial)),
                notify,
            },
            rx,
        )
    }

    fn publish(&self, snapshot: Arc<ChatSnapshot>) {
        *self
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = snapshot;
        match self.notify.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => {}
            Err(TrySendError::Disconnected(())) => {}
        }
    }

    fn current(&self) -> Arc<ChatSnapshot> {
        self.latest
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl EngineHandle {
    pub fn start(paths: RuntimePaths) -> Result<Self> {
        // Unbounded so critical commands (Submit/Abort/Shutdown) are never
        // dropped when the engine is briefly backlogged; the engine drains the
        // channel in a tokio::select! loop, so real backpressure is bounded by
        // the UI event rate.
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (bus, _notify_rx) = SnapshotBus::pair(Arc::new(ChatSnapshot::starting()));
        let bus_for_thread = bus.clone();
        let _thread: JoinHandle<()> = std::thread::Builder::new()
            .name("miumiu-engine".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        bus_for_thread.publish(Arc::new(ChatSnapshot::boot_error(format!(
                            "Failed to start runtime: {error}"
                        ))));
                        return;
                    }
                };
                runtime.block_on(engine_loop(paths, command_rx, bus_for_thread));
            })?;

        let handle = Self {
            commands: command_tx,
            snapshots: bus,
        };
        Ok(handle)
    }

    pub fn send(&self, command: DesktopCommand) {
        // Unbounded send: never drops Submit/Abort/Shutdown.
        let _ = self.commands.send(command);
    }

    pub fn current_snapshot(&self) -> Arc<ChatSnapshot> {
        self.snapshots.current()
    }
}

struct EngineState {
    app: ChatTuiApp,
    revision: u64,
    input_revision: u64,
    bus: SnapshotBus,
    dirty: bool,
    next_publish: Option<Instant>,
    gui: GuiExtras,
}

impl EngineState {
    fn publish(&mut self, coalesce: bool) {
        if coalesce {
            self.dirty = true;
            let when = Instant::now() + STREAM_FRAME_INTERVAL;
            self.next_publish = Some(
                self.next_publish
                    .map(|existing| existing.min(when))
                    .unwrap_or(when),
            );
            return;
        }
        self.flush();
    }

    fn flush(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.dirty = false;
        self.next_publish = None;
        let snapshot =
            ChatSnapshot::from_app(&self.app, self.revision, self.input_revision, &self.gui);
        self.bus.publish(Arc::new(snapshot));
    }

    fn bump_input(&mut self) {
        self.input_revision = self.input_revision.saturating_add(1);
    }
}

async fn connect_once(paths: RuntimePaths) -> Result<ChatTuiApp> {
    let daemon = Arc::new(DaemonClient::connect_or_start(&paths).await?);
    let bootstrap = daemon.bootstrap().await?;
    Ok(ChatTuiApp::new(daemon, bootstrap, paths))
}

async fn engine_loop(
    paths: RuntimePaths,
    mut commands: mpsc::UnboundedReceiver<DesktopCommand>,
    bus: SnapshotBus,
) {
    'reconnect: loop {
        let mut app = match connect_once(paths.clone()).await {
            Ok(app) => app,
            Err(error) => {
                bus.publish(Arc::new(ChatSnapshot::boot_error(error.to_string())));
                // Stay alive so the user can retry without restarting the app.
                loop {
                    match commands.recv().await {
                        None | Some(DesktopCommand::Shutdown) => return,
                        Some(DesktopCommand::RetryConnection) => continue 'reconnect,
                        Some(_) => continue, // ignore other commands while disconnected
                    }
                }
            }
        };

        app.restore_initial_session().await;
        let _ = app.handle_sessions_command().await;
        app.close_session_picker();
        let (_discard_tx, discard_rx) = mpsc::channel(1);
        let mut events_rx = std::mem::replace(&mut app.events_rx, discard_rx);

        let (refresh_tx, mut refresh_rx) = mpsc::channel(8);

        let gui = GuiExtras {
            connection: DesktopConnection {
                phase: ConnectionPhase::Ready,
                message: String::new(),
            },
            model_route: model_route_from_app(&app),
            ..GuiExtras::default()
        };
        let mut state = EngineState {
            app,
            revision: 0,
            input_revision: 0,
            bus,
            dirty: false,
            next_publish: None,
            gui,
        };
        state.flush();

        // Kick off background refreshes so the panel is populated without
        // blocking the first frame.
        spawn_context_refresh(&state.app, refresh_tx.clone());
        spawn_memory_refresh(&state.app, refresh_tx.clone());
        // Cache observation (cached_input_tokens) arrives on the in-process
        // AgentEvent::Progress stream owned by the TUI controller; it is not
        // yet projected to the desktop bus, so gui.cache stays None until then.
        // None is rendered as "cache: not reported" — never derive a hit rate.

        loop {
            let confirmation_deadline = state.app.next_confirmation_deadline();
            let coalesce_deadline = state.next_publish;

            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { break 'reconnect };
                    if matches!(command, DesktopCommand::Shutdown) {
                        if let Some(subscriber) = state.app.runtime_subscriber.take() { subscriber.abort(); }
                        break 'reconnect;
                    }
                    let quit = apply_command(&mut state, command, refresh_tx.clone()).await;
                    state.publish(false);
                    if quit || state.app.should_quit {
                        if let Some(subscriber) = state.app.runtime_subscriber.take() { subscriber.abort(); }
                        break 'reconnect;
                    }
                }
                event = events_rx.recv() => {
                    let Some(event) = event else {
                        state.gui.connection = DesktopConnection {
                            phase: ConnectionPhase::Disconnected,
                            message: "Disconnected from daemon".to_string(),
                        };
                        state.publish(false);
                        break 'reconnect;
                    };
                    // A RuntimeResync after a reconnect must not clobber a
                    // conversation the user is currently streaming into; defer
                    // it until the turn settles.
                    // Connection phase is driven by real SSE resync/unavailable
                    // signals, not by the Retry button.
                    match &event {
                        AppEvent::RuntimeResync { .. } => {
                            state.gui.connection = DesktopConnection {
                                phase: ConnectionPhase::Ready,
                                message: String::new(),
                            };
                        }
                        AppEvent::DaemonUnavailable(msg) => {
                            state.gui.connection = DesktopConnection {
                                phase: ConnectionPhase::Disconnected,
                                message: format!("disconnected: {msg}"),
                            };
                        }
                        _ => {}
                    }
                    let defer_resync = matches!(event, AppEvent::RuntimeResync { .. }) && state.app.pending;
                    let coalesce = matches!(
                        event,
                        AppEvent::Conversation(_)
                    );
                    if !defer_resync {
                        if let Err(error) = state.app.handle_app_event(event).await {
                            tracing::warn!("desktop event failed: {error}");
                        }
                    }
                    state.publish(coalesce);
                }
                outcome = refresh_rx.recv() => {
                    if let Some(outcome) = outcome {
                        apply_refresh_outcome(&mut state, outcome);
                        state.publish(false);
                    }
                }
                _ = async {
                    if let Some(deadline) = confirmation_deadline {
                        sleep_until(TokioInstant::from_std(deadline)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    state.app.expire_confirmations(Instant::now());
                    state.publish(false);
                }
                _ = async {
                    if let Some(deadline) = coalesce_deadline {
                        sleep_until(TokioInstant::from_std(deadline)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if state.dirty {
                        state.flush();
                    }
                }
            }
        }
    }
}

fn spawn_context_refresh(app: &ChatTuiApp, refresh_tx: mpsc::Sender<RefreshOutcome>) {
    let daemon = app.daemon.clone();
    let session = app.active_session.clone();
    tokio::spawn(async move {
        let result = read_context_layers(&daemon, &session).await;
        let _ = refresh_tx
            .send(RefreshOutcome::Context {
                session,
                result: Box::new(result),
            })
            .await;
    });
}

fn spawn_memory_refresh(app: &ChatTuiApp, refresh_tx: mpsc::Sender<RefreshOutcome>) {
    let daemon = app.daemon.clone();
    let session = app.active_session.clone();
    tokio::spawn(async move {
        let result = read_memory_records(&daemon).await;
        let _ = refresh_tx
            .send(RefreshOutcome::Memory { session, result })
            .await;
    });
}

async fn read_context_layers(daemon: &DaemonClient, session: &str) -> Result<ContextView, String> {
    // L3 = MMDB raw history authority, readable via /context/read.
    let history = daemon
        .read_context(&ContextReadRequest::History {
            session: session.to_string(),
            after: 0,
            limit: 20,
        })
        .await;
    let prefix = match history {
        Ok(value) => {
            // Surface real record summaries/sequences, not just a byte count.
            let mut items: Vec<ContextItemView> = Vec::new();
            if let Some(arr) = value.as_array() {
                for (i, rec) in arr.iter().enumerate().take(5) {
                    let seq = rec
                        .get("sequence")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(i as u64);
                    let kind = rec.get("kind").and_then(|v| v.as_str()).unwrap_or("record");
                    let preview = rec
                        .get("text")
                        .and_then(|v| v.as_str())
                        .or_else(|| rec.get("summary").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .chars()
                        .take(80)
                        .collect::<String>();
                    items.push(ContextItemView {
                        label: format!("#{seq} {kind}"),
                        detail: preview,
                    });
                }
                if arr.is_empty() {
                    items.push(ContextItemView {
                        label: "mmdb history".to_string(),
                        detail: "no records yet".to_string(),
                    });
                }
            } else {
                items.push(ContextItemView {
                    label: "mmdb history".to_string(),
                    detail: "history readable".to_string(),
                });
            }
            ContextLayer {
                title: "L3 · MMDB history",
                provided: true,
                note: None,
                items,
                revision: None,
                watermark: None,
            }
        }
        Err(error) => ContextLayer {
            title: "L3 · MMDB history",
            provided: false,
            note: Some(format!("unavailable: {error}")),
            items: Vec::new(),
            revision: None,
            watermark: None,
        },
    };
    Ok(ContextView {
        stable: ContextLayer {
            title: "L1 · Model window",
            provided: false,
            note: Some("hot model window not exposed to desktop".to_string()),
            items: Vec::new(),
            revision: None,
            watermark: None,
        },
        prefix,
        working: ContextLayer {
            title: "L2 · Working context",
            provided: false,
            note: Some("working context snapshot not exposed to desktop".to_string()),
            items: Vec::new(),
            revision: None,
            watermark: None,
        },
    })
}

async fn read_memory_records(daemon: &DaemonClient) -> Result<DesktopMemory, String> {
    use crate::memory::system::OperatorMemoryCommand;
    match daemon
        .execute_memory(&OperatorMemoryCommand::Recall {
            query: String::new(),
            limit: 20,
        })
        .await
    {
        Ok(crate::memory::system::MemoryResponse::Recall { batch }) => {
            let records = batch
                .citations
                .into_iter()
                .map(|c| MemoryRecordView {
                    id: format!("{:?}", c.record),
                    label: format!("{:?}", c.scope),
                    preview: c.text.chars().take(160).collect(),
                    revision: c.revision,
                })
                .collect();
            Ok(DesktopMemory {
                records,
                note: None,
            })
        }
        Ok(_) => Ok(DesktopMemory {
            records: Vec::new(),
            note: Some("no memories".to_string()),
        }),
        Err(error) => Ok(DesktopMemory {
            records: Vec::new(),
            note: Some(format!("memory unavailable: {error}")),
        }),
    }
}

fn apply_refresh_outcome(state: &mut EngineState, outcome: RefreshOutcome) {
    match outcome {
        RefreshOutcome::Context { session, result } => {
            state.gui.refresh.context = false;
            // Drop stale results after a session switch.
            if session != state.app.active_session {
                return;
            }
            match *result {
                Ok(view) => state.gui.context = view,
                Err(error) => {
                    state.gui.context.prefix.note = Some(error);
                }
            }
        }
        RefreshOutcome::Memory { session, result } => {
            state.gui.refresh.memory = false;
            if session != state.app.active_session {
                return;
            }
            match result {
                Ok(mem) => state.gui.memory = mem,
                Err(error) => state.gui.memory.note = Some(error),
            }
        }
    }
}

async fn apply_command(
    state: &mut EngineState,
    command: DesktopCommand,
    refresh_tx: mpsc::Sender<RefreshOutcome>,
) -> bool {
    match command {
        DesktopCommand::Submit => {
            if state.app.confirm_armed() {
                return state.app.should_quit;
            }
            if state.app.slash_popup_visible() && state.app.should_complete_slash_on_enter() {
                state.app.apply_selected_slash_completion();
                state.bump_input();
            } else if state.app.file_popup_visible() && state.app.should_complete_file_on_enter() {
                state.app.apply_selected_file_completion();
                state.bump_input();
            } else if state.app.session_picker_open {
                state.app.activate_selected_session().await;
                state.bump_input();
            } else if let Err(error) = state.app.submit_input().await {
                state
                    .app
                    .push_system_message(&format!("Could not send: {error}"));
            } else {
                state.bump_input();
            }
        }
        DesktopCommand::SetInput { text, cursor } => {
            state.app.set_composer_text(text, cursor);
            state.app.refresh_file_matches().await;
        }
        DesktopCommand::Abort => state.app.handle_abort_command().await,
        DesktopCommand::TogglePanel => state.app.toggle_panel(),
        DesktopCommand::ToggleThinking => state.app.toggle_thinking(),
        DesktopCommand::ToggleOperations => state.app.toggle_operations(),
        DesktopCommand::OpenSessions => {
            state.app.handle_sessions_command().await;
        }
        DesktopCommand::CloseSessions => state.app.close_session_picker(),
        DesktopCommand::NewSession => {
            let id = uuid::Uuid::new_v4().to_string();
            state.app.switch_to_session(&id, true).await;
        }
        DesktopCommand::SelectSession(id) => {
            state.app.close_session_picker();
            state.app.switch_to_session(&id, false).await;
        }
        DesktopCommand::SessionQuery(query) => {
            state.app.session_picker_query = query;
            state.app.refresh_session_picker_matches();
        }
        DesktopCommand::SessionNext => state.app.select_next_session(),
        DesktopCommand::SessionPrev => state.app.select_previous_session(),
        DesktopCommand::SessionActivate => state.app.activate_selected_session().await,
        DesktopCommand::SlashNext => state.app.select_next_slash(),
        DesktopCommand::SlashPrev => state.app.select_previous_slash(),
        DesktopCommand::ConfirmSlash => {
            if state.app.apply_selected_slash_completion() {
                state.bump_input();
            }
        }
        DesktopCommand::FileNext => state.app.select_next_file(),
        DesktopCommand::FilePrev => state.app.select_previous_file(),
        DesktopCommand::ConfirmFile => {
            if state.app.apply_selected_file_completion() {
                state.bump_input();
            }
        }
        DesktopCommand::Escape => state.app.handle_escape().await,
        DesktopCommand::Interrupt => state.app.handle_interrupt().await,
        DesktopCommand::ConfirmArmed => {
            if state.app.confirm_armed() {
                return true;
            }
        }
        DesktopCommand::DisarmConfirmations => state.app.disarm_confirmations(),
        DesktopCommand::ToggleBlock(key) => state.app.toggle_block(&key),
        DesktopCommand::InspectBlock(key) => state.app.inspect_block(&key).await,
        DesktopCommand::CloseDetail => state.app.close_detail(),
        DesktopCommand::ScrollDetail(delta) => state.app.scroll_detail(delta),
        DesktopCommand::SelectBlock(key) => {
            state.app.selected_block = Some(key);
        }
        DesktopCommand::HistoryPrev => {
            state.app.history_previous();
            state.bump_input();
        }
        DesktopCommand::HistoryNext => {
            state.app.history_next();
            state.bump_input();
        }
        DesktopCommand::RunSlash(command) => {
            if let Err(error) = state.app.handle_command(&command).await {
                state
                    .app
                    .push_system_message(&format!("Command failed: {error}"));
            }
            state.bump_input();
            if state.app.should_quit {
                return true;
            }
        }
        DesktopCommand::RefreshContext => {
            state.gui.refresh.context = true;
            spawn_context_refresh(&state.app, refresh_tx);
        }
        DesktopCommand::RefreshMemory => {
            state.gui.refresh.memory = true;
            spawn_memory_refresh(&state.app, refresh_tx.clone());
        }
        DesktopCommand::RefreshModelRoute => {
            // Rebuild from the controller's bootstrap data so available/key_source
            // are never blanked out by a partial refresh.
            state.gui.refresh.route = true;
            state.gui.model_route = model_route_from_app(&state.app);
            state.gui.refresh.route = false;
        }
        DesktopCommand::SelectModelRoute { provider, model } => {
            let daemon = state.app.daemon.clone();
            if let Err(error) = daemon.set_chat_route(&provider, &model).await {
                state
                    .app
                    .push_system_message(&format!("Could not switch model: {error}"));
            } else {
                state.gui.model_route.provider = provider;
                state.gui.model_route.model = model;
            }
        }
        DesktopCommand::RetryConnection => {
            // Mark Starting; Ready is asserted only when the next RuntimeResync
            // arrives. The runtime subscriber auto-retries the SSE stream.
            state.gui.connection = DesktopConnection {
                phase: ConnectionPhase::Starting,
                message: "Reconnecting…".to_string(),
            };
            state.app.spawn_runtime_subscribers();
        }
        DesktopCommand::Shutdown => return true,
    }
    false
}
