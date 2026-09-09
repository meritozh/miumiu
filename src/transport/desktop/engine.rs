use std::sync::mpsc::{self as std_mpsc, Receiver as StdReceiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, Instant as TokioInstant};

use crate::memory::paths::RuntimePaths;
use crate::runtime::chat_runtime::ChatRuntime;
use crate::transport::tui::state::AppEvent;
use crate::transport::tui::state::ChatTuiApp;

use super::snapshot::ChatSnapshot;

const STREAM_FRAME_INTERVAL: Duration = Duration::from_millis(120);

#[derive(Debug, Clone)]
pub(crate) enum DesktopCommand {
    Submit,
    SetInput { text: String, cursor: usize },
    Abort,
    TogglePanel,
    ToggleThinking,
    ToggleOperations,
    OpenSessions,
    CloseSessions,
    NewSession,
    SelectSession(String),
    SessionQuery(String),
    SessionNext,
    SessionPrev,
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
    DisarmConfirmations,
    ToggleBlock(String),
    InspectBlock(String),
    CloseDetail,
    ScrollDetail(i32),
    SelectBlock(String),
    HistoryPrev,
    HistoryNext,
    RunSlash(String),
    Shutdown,
}

#[derive(Clone)]
pub(crate) struct EngineHandle {
    commands: mpsc::Sender<DesktopCommand>,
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
        let (command_tx, command_rx) = mpsc::channel(64);
        let (bus, notify_rx) = SnapshotBus::pair(Arc::new(ChatSnapshot::boot_error(
            "Starting MiuMiu…".into(),
        )));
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
        let _ = notify_rx;
        Ok(handle)
    }

    pub fn send(&self, command: DesktopCommand) {
        let _ = self.commands.try_send(command);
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
        let snapshot = ChatSnapshot::from_app(&self.app, self.revision, self.input_revision);
        self.bus.publish(Arc::new(snapshot));
    }

    fn bump_input(&mut self) {
        self.input_revision = self.input_revision.saturating_add(1);
    }
}

async fn engine_loop(
    paths: RuntimePaths,
    mut commands: mpsc::Receiver<DesktopCommand>,
    bus: SnapshotBus,
) {
    let runtime = match ChatRuntime::start(&paths).await {
        Ok(runtime) => Arc::new(runtime),
        Err(error) => {
            bus.publish(Arc::new(ChatSnapshot::boot_error(error.to_string())));
            while let Some(command) = commands.recv().await {
                if matches!(command, DesktopCommand::Shutdown) {
                    break;
                }
            }
            return;
        }
    };

    let mut app = ChatTuiApp::new(runtime.clone(), paths);
    app.restore_initial_session().await;
    let _ = app.handle_sessions_command().await;
    app.close_session_picker();
    let (_discard_tx, discard_rx) = mpsc::channel(1);
    let mut events_rx = std::mem::replace(&mut app.events_rx, discard_rx);

    let mut state = EngineState {
        app,
        revision: 0,
        input_revision: 0,
        bus,
        dirty: false,
        next_publish: None,
    };
    state.flush();

    loop {
        let confirmation_deadline = state.app.next_confirmation_deadline();
        let coalesce_deadline = state.next_publish;

        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                if matches!(command, DesktopCommand::Shutdown) {
                    let _ = runtime.shutdown(Duration::from_secs(10)).await;
                    break;
                }
                let quit = apply_command(&mut state, command).await;
                state.publish(false);
                if quit || state.app.should_quit {
                    let _ = runtime.shutdown(Duration::from_secs(10)).await;
                    break;
                }
            }
            event = events_rx.recv() => {
                let Some(event) = event else { break };
                let coalesce = matches!(
                    event,
                    AppEvent::Conversation(_) | AppEvent::ConversationSnapshot(_)
                );
                if let Err(error) = state.app.handle_app_event(event).await {
                    tracing::warn!("desktop event failed: {error}");
                }
                state.publish(coalesce);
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

async fn apply_command(state: &mut EngineState, command: DesktopCommand) -> bool {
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
        DesktopCommand::Abort => state.app.handle_abort_command(),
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
        DesktopCommand::Escape => state.app.handle_escape(),
        DesktopCommand::Interrupt => state.app.handle_interrupt(),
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
        DesktopCommand::Shutdown => return true,
    }
    false
}

impl EngineHandle {
    pub fn attach_notify(&self) -> StdReceiver<()> {
        // Recreate a notify pipe by watching the mutex with a helper thread
        // that compares Arc pointers.
        let (tx, rx) = std_mpsc::sync_channel(8);
        let latest = self.snapshots.latest.clone();
        std::thread::Builder::new()
            .name("miumiu-snapshot-watch".into())
            .spawn(move || {
                let mut current = latest
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                loop {
                    std::thread::sleep(Duration::from_millis(16));
                    let next = latest
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    if !Arc::ptr_eq(&current, &next) {
                        current = next;
                        if tx.send(()).is_err() {
                            break;
                        }
                    }
                }
            })
            .ok();
        rx
    }
}
