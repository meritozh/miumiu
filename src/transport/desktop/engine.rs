//! Application-owned protocol actor. The command queue is bounded and reports
//! saturation. All readers and requests are owned and drained on application exit.
use super::{
    session::{self, SessionDelivery},
    snapshot::{ChatSnapshot, PanelData, PanelQuery, SubmissionState},
};
use crate::{
    daemon::{
        client::{ChatResponse, ChatSubmission, DaemonClient},
        protocol::SessionHistoryRequest,
    },
    memory::paths::RuntimePaths,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) enum DesktopCommand {
    Harness {
        session: String,
        generation: u64,
        operation: super::harness::Operation,
    },
    Submit {
        session: String,
        generation: u64,
        draft_revision: u64,
        submission: ChatSubmission,
        skill: Option<String>,
    },
    Retry {
        session: String,
        generation: u64,
    },
    SelectSession(String),
    NewSession,
    Refresh,
    LoadPanel(PanelQuery, String),
    Abort {
        session: String,
        message_id: String,
    },
    Clear {
        session: String,
        generation: u64,
    },
    Undo {
        session: String,
        generation: u64,
    },
    Model {
        provider: String,
        model: String,
    },
}
#[derive(Clone)]
pub(crate) struct EngineHandle {
    inner: Arc<EngineInner>,
}
struct EngineInner {
    commands: mpsc::Sender<DesktopCommand>,
    work: super::work::WorkHandle,
    snapshots: watch::Receiver<Arc<ChatSnapshot>>,
    stop: CancellationToken,
    thread: Mutex<Option<JoinHandle<()>>>,
}
impl Drop for EngineInner {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(thread) = self
            .thread
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = thread.join();
        }
    }
}
impl EngineHandle {
    pub fn start(paths: RuntimePaths) -> anyhow::Result<Self> {
        let (commands, rx) = mpsc::channel(64);
        let (work, work_channels) = super::work::channel();
        let (tx, snapshots) = watch::channel(Arc::new(ChatSnapshot::default()));
        let stop = CancellationToken::new();
        let token = stop.clone();
        let thread = std::thread::Builder::new()
            .name("miumiu-desktop-connection".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        runtime.block_on(run(paths, rx, tx, work_channels, token));
                        runtime.shutdown_timeout(Duration::from_secs(3));
                    }
                    Err(error) => {
                        tx.send_replace(Arc::new(ChatSnapshot {
                            error: Some(error.to_string()),
                            ..Default::default()
                        }));
                    }
                }
            })?;
        Ok(Self {
            inner: Arc::new(EngineInner {
                commands,
                work,
                snapshots,
                stop,
                thread: Mutex::new(Some(thread)),
            }),
        })
    }
    pub fn send(&self, command: DesktopCommand) -> Result<(), String> {
        self.inner.commands.try_send(command).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => "Too many pending actions. Try again.".into(),
            mpsc::error::TrySendError::Closed(_) => {
                "Connection is closed. Reopen MiuMiu to reconnect.".into()
            }
        })
    }
    pub fn work(&self) -> super::work::WorkHandle {
        self.inner.work.clone()
    }
    pub fn snapshots(&self) -> watch::Receiver<Arc<ChatSnapshot>> {
        self.inner.snapshots.clone()
    }
    /// Stop and join the connection actor when the NSH workspace is disposed.
    pub fn shutdown(&self) {
        self.inner.stop.cancel();
        if let Some(thread) = self
            .inner
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = thread.join();
        }
    }
}

struct Outgoing {
    request: ChatSubmission,
    state: SubmissionState,
    request_id: Option<String>,
    prepared: bool,
}
enum ResultEvent {
    Harness {
        session: String,
        generation: u64,
        result: Result<String, String>,
    },
    Panel {
        request: u64,
        query: PanelQuery,
        result: Result<Vec<String>, String>,
    },
    Prepared {
        session: String,
        id: String,
        result: Result<ChatSubmission, String>,
    },
    Accepted {
        session: String,
        id: String,
        request_id: String,
    },
    Finished {
        session: String,
        id: String,
        result: Result<(), String>,
    },
    Created(Result<String, String>),
    Changed {
        session: String,
        generation: u64,
        result: Result<(), String>,
    },
}
use super::outbox::{Outbox, SavedRequest};
struct Actor {
    outbox: Outbox,
    client: DaemonClient,
    snapshot: ChatSnapshot,
    outgoing: HashMap<String, Outgoing>,
    connection: Option<tokio::task::JoinHandle<()>>,
    requests: tokio::task::JoinSet<()>,
    updates: mpsc::Sender<SessionDelivery>,
    results: mpsc::Sender<ResultEvent>,
}
impl Actor {
    async fn switch(&mut self, id: String) {
        let changed = self.snapshot.session_id != id;
        self.outbox.last_session = Some(id.clone());
        let persistence_error = self
            .outbox
            .sync()
            .err()
            .map(|error| format!("Could not save session: {error}"));
        if let Some(task) = self.connection.take() {
            task.abort();
            let _ = task.await;
        }
        self.snapshot.generation += 1;
        self.snapshot.session_id = id.clone();
        self.snapshot.connected = false;
        self.snapshot.working_context = PanelData::Unloaded;
        self.snapshot.context_history = PanelData::Unloaded;
        self.snapshot.memory = PanelData::Unloaded;
        if changed {
            self.snapshot.harness = Default::default();
            self.snapshot.harness_feedback = None;
            self.snapshot.usage = None;
            self.snapshot.conversation = Arc::new(Vec::new());
        }
        self.snapshot.rebuild();
        self.snapshot.error = persistence_error;
        self.connection = Some(tokio::spawn(session::subscribe(
            self.client.clone(),
            id,
            self.snapshot.generation,
            self.updates.clone(),
        )));
    }
    fn send_request(&mut self, session: String) {
        let Some(out) = self.outgoing.get_mut(&session) else {
            return;
        };
        out.state.running = true;
        out.state.error = None;
        let request = out.request.clone();
        let client = self.client.clone();
        let tx = self.results.clone();
        self.requests.spawn(async move {
            let id = request.message_id.clone();
            let result = async {
                match client.submit_chat(&session, &request).await? {
                    ChatResponse::Existing(receipt) => {
                        let _ = tx
                            .send(ResultEvent::Accepted {
                                session: session.clone(),
                                id: id.clone(),
                                request_id: receipt.request.request_id,
                            })
                            .await;
                    }
                    ChatResponse::Stream {
                        request_id,
                        mut events,
                    } => {
                        let _ = tx
                            .send(ResultEvent::Accepted {
                                session: session.clone(),
                                id: id.clone(),
                                request_id,
                            })
                            .await;
                        let result = loop {
                            match events.recv().await {
                                Some(Ok(crate::agent::types::AgentEvent::Done { .. })) => {
                                    break Ok(())
                                }
                                Some(Ok(crate::agent::types::AgentEvent::Error { message })) => {
                                    break Err(anyhow::anyhow!(message))
                                }
                                Some(Err(error)) => break Err(anyhow::anyhow!(error)),
                                None => {
                                    break Err(anyhow::anyhow!(
                                    "Response interrupted. Retry to retrieve the saved receipt."
                                ))
                                }
                                _ => {}
                            }
                        };
                        events.shutdown().await;
                        result?;
                    }
                }
                Ok(())
            }
            .await
            .map_err(|e: anyhow::Error| e.to_string());
            let _ = tx
                .send(ResultEvent::Finished {
                    session,
                    id,
                    result,
                })
                .await;
        });
    }
    async fn command(&mut self, command: DesktopCommand) {
        if self.requests.len() >= 32 {
            if let DesktopCommand::Submit { submission, .. } = &command {
                self.snapshot.rejected_message = Some(submission.message_id.clone());
            }
            self.snapshot.error =
                Some("Too many requests are in progress. Try again when one finishes.".into());
            return;
        }
        let undo = matches!(&command, DesktopCommand::Undo { .. });
        match command {
            DesktopCommand::Harness {
                session,
                generation,
                operation,
            } => {
                if session != self.snapshot.session_id || generation != self.snapshot.generation {
                    return;
                }
                let client = self.client.clone();
                let tx = self.results.clone();
                self.requests.spawn(async move {
                    let result = operation
                        .perform(&client, &session)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx
                        .send(ResultEvent::Harness {
                            session,
                            generation,
                            result,
                        })
                        .await;
                });
            }
            DesktopCommand::SelectSession(id) => {
                self.switch(id).await;
            }
            DesktopCommand::Refresh => {
                self.switch(self.snapshot.session_id.clone()).await;
            }
            DesktopCommand::Submit {
                session,
                generation,
                draft_revision,
                submission,
                skill,
            } => {
                self.snapshot.rejected_message = Some(submission.message_id.clone());
                if session != self.snapshot.session_id || generation != self.snapshot.generation {
                    self.snapshot.error = Some(
                        "Session changed. Send the draft again in the intended session.".into(),
                    );
                    return;
                }
                if self.outgoing.get(&session).is_some_and(|v| v.state.running) {
                    self.snapshot.error =
                        Some("A message is still running in this session.".into());
                    return;
                }
                self.outgoing.retain(|id, out| {
                    id == &session || out.state.running || out.state.error.is_some()
                });
                if self.outgoing.len() >= 32 && !self.outgoing.contains_key(&session) {
                    self.snapshot.error=Some("Too many retained session requests. Finish or retry the pending messages first.".into());
                    return;
                }
                self.snapshot.rejected_message = None;
                let id = submission.message_id.clone();
                let state = SubmissionState {
                    message_id: id.clone(),
                    draft_revision,
                    canonical: submission.canonical_message.clone(),
                    accepted: false,
                    retryable: false,
                    running: true,
                    error: None,
                };
                self.outgoing.insert(
                    session.clone(),
                    Outgoing {
                        request: submission.clone(),
                        state,
                        request_id: None,
                        prepared: false,
                    },
                );
                let client = self.client.clone();
                let tx = self.results.clone();
                self.requests.spawn(async move{
                    let result=async {
                        let mut request=submission;
                        let prefix=crate::transport::input::build_file_reference_prefix(&client,&session,&request.canonical_message).await;
                        if !prefix.is_empty(){request.model_message=format!("{prefix}\n\n{}",request.model_message);}
                        if let Some(skill)=skill {request.model_message=format!("Use the selected skill `{skill}` for this request. Load it through the skill tool.\n\n{}",request.model_message);}
                        Ok(request)
                    }.await;
                    let _=tx.send(ResultEvent::Prepared{session,id,result}).await;
                });
            }
            DesktopCommand::Retry {
                session,
                generation,
            } => {
                if session != self.snapshot.session_id || generation != self.snapshot.generation {
                    return;
                }
                if self
                    .outgoing
                    .get(&session)
                    .is_some_and(|o| o.prepared && !o.state.running)
                {
                    self.send_request(session);
                }
            }
            DesktopCommand::Abort {
                session,
                message_id,
            } => {
                if let Some(id) = self
                    .outgoing
                    .get(&session)
                    .filter(|o| o.state.message_id == message_id)
                    .and_then(|o| o.request_id.clone())
                {
                    let client = self.client.clone();
                    let tx = self.results.clone();
                    let generation = self.snapshot.generation;
                    self.requests.spawn(async move {
                        let result = client
                            .cancel_chat_request(&session, &id)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx
                            .send(ResultEvent::Changed {
                                session,
                                generation,
                                result,
                            })
                            .await;
                    });
                } else {
                    self.snapshot.error=Some("Still waiting for the request receipt. Retry cancellation after it arrives.".into());
                }
            }
            DesktopCommand::NewSession => {
                let client = self.client.clone();
                let tx = self.results.clone();
                self.requests.spawn(async move {
                    let _ = tx
                        .send(ResultEvent::Created(
                            client.create_session().await.map_err(|e| e.to_string()),
                        ))
                        .await;
                });
            }
            DesktopCommand::Clear {
                session,
                generation,
            }
            | DesktopCommand::Undo {
                session,
                generation,
            } => {
                if session != self.snapshot.session_id || generation != self.snapshot.generation {
                    return;
                }
                let client = self.client.clone();
                let tx = self.results.clone();
                self.requests.spawn(async move {
                    let result = if undo {
                        client
                            .update_session_history(&session, &SessionHistoryRequest::Undo)
                            .await
                            .map(|_| ())
                    } else {
                        client.clear_session(&session).await
                    }
                    .map_err(|e| e.to_string());
                    let _ = tx
                        .send(ResultEvent::Changed {
                            session,
                            generation,
                            result,
                        })
                        .await;
                });
            }
            DesktopCommand::LoadPanel(query, memory_query) => {
                let changed =
                    query == PanelQuery::Memory && memory_query != self.snapshot.memory_query;
                if query == PanelQuery::Memory {
                    if memory_query.trim().is_empty() {
                        return;
                    }
                    self.snapshot.memory_query = memory_query.clone();
                }
                let run = self
                    .snapshot
                    .conversation
                    .last()
                    .map(|turn| turn.run_id.clone());
                let request = self.snapshot.revision;
                let field = self.snapshot.panel_data_mut(query);
                if !changed && matches!(field, PanelData::Loading(_)) {
                    return;
                }
                *field = PanelData::Loading(request);
                let client = self.client.clone();
                let tx = self.results.clone();
                let session = self.snapshot.session_id.clone();
                self.requests.spawn(async move {
                    let result = super::inspector::read(
                        &client,
                        &session,
                        run.as_deref(),
                        query,
                        &memory_query,
                    )
                    .await
                    .map_err(|e| e.to_string());
                    let _ = tx
                        .send(ResultEvent::Panel {
                            request,
                            query,
                            result,
                        })
                        .await;
                });
            }
            DesktopCommand::Model { provider, model } => {
                let client = self.client.clone();
                let tx = self.results.clone();
                let session = self.snapshot.session_id.clone();
                let generation = self.snapshot.generation;
                self.requests.spawn(async move {
                    let result = client
                        .set_chat_route(&provider, &model, None)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx
                        .send(ResultEvent::Changed {
                            session,
                            generation,
                            result,
                        })
                        .await;
                });
            }
        }
    }
    async fn result(&mut self, event: ResultEvent) {
        match event {
            ResultEvent::Harness {
                session,
                generation,
                result,
            } => {
                if session == self.snapshot.session_id && generation == self.snapshot.generation {
                    self.snapshot.harness_feedback = Some(result.unwrap_or_else(|e| e).into());
                }
            }
            ResultEvent::Panel {
                request,
                query,
                result,
            } => {
                self.snapshot
                    .panel_data_mut(query)
                    .complete(request, result);
            }
            ResultEvent::Prepared {
                session,
                id,
                result,
            } => {
                let Some(out) = self
                    .outgoing
                    .get_mut(&session)
                    .filter(|o| o.request.message_id == id)
                else {
                    return;
                };
                match result {
                    Ok(request) => {
                        let saved = SavedRequest {
                            session: session.clone(),
                            request: request.clone(),
                            draft_revision: out.state.draft_revision,
                            accepted: false,
                            request_id: None,
                        };
                        if let Err(error) = self.outbox.remember(saved) {
                            out.state.running = false;
                            out.state.error = Some(format!("Message was not sent: {error}"));
                            return;
                        }
                        out.request = request;
                        out.prepared = true;
                        out.state.retryable = true;
                        self.send_request(session);
                    }
                    Err(error) => {
                        out.state.running = false;
                        out.state.error = Some(error);
                    }
                }
            }
            ResultEvent::Accepted {
                session,
                id,
                request_id,
            } => {
                if let Some(out) = self
                    .outgoing
                    .get_mut(&session)
                    .filter(|o| o.request.message_id == id)
                {
                    out.state.accepted = true;
                    out.request_id = Some(request_id.clone());
                    if let Some(mut saved) = self.outbox.requests.get(&session).cloned() {
                        saved.accepted = true;
                        saved.request_id = Some(request_id);
                        if let Err(error) = self.outbox.remember(saved) {
                            out.state.error = Some(format!(
                                "Receipt arrived but local retry storage failed: {error}"
                            ));
                        }
                    }
                }
            }
            ResultEvent::Finished {
                session,
                id,
                result,
            } => {
                if let Some(out) = self
                    .outgoing
                    .get_mut(&session)
                    .filter(|o| o.request.message_id == id)
                {
                    out.state.running = false;
                    out.state.error = result.err();
                    if out.state.error.is_none() {
                        if let Err(error) = self.outbox.forget(&session) {
                            out.state.error =
                                Some(format!("Receipt saved; local cleanup failed: {error}"));
                        }
                    }
                }
                if self.snapshot.session_id == session {
                    self.switch(session).await;
                }
            }
            ResultEvent::Created(result) => match result {
                Ok(id) => self.switch(id).await,
                Err(error) => self.snapshot.error = Some(error),
            },
            ResultEvent::Changed {
                session,
                generation,
                result,
            } => {
                if session == self.snapshot.session_id && generation == self.snapshot.generation {
                    match result {
                        Ok(()) => self.switch(session).await,
                        Err(error) => self.snapshot.error = Some(error),
                    }
                }
            }
        }
    }
}
async fn run(
    paths: RuntimePaths,
    mut commands: mpsc::Receiver<DesktopCommand>,
    snapshots: watch::Sender<Arc<ChatSnapshot>>,
    work_channels: super::work::WorkChannels,
    stop: CancellationToken,
) {
    let mut startup_snapshot = ChatSnapshot::default();
    let (client, bootstrap) = loop {
        let connect = async {
            let client = DaemonClient::connect_or_start(&paths).await?;
            let bootstrap = client.bootstrap().await?;
            anyhow::Ok((client, bootstrap))
        };
        let error = tokio::select! {
            _ = stop.cancelled() => return,
            result = connect => match result { Ok(connected) => break connected,Err(error)=>error },
        };
        super::work::startup_failed(&work_channels, &error.to_string());
        startup_snapshot.error = Some(error.to_string());
        startup_snapshot.revision += 1;
        snapshots.send_replace(Arc::new(startup_snapshot.clone()));
        loop {
            tokio::select! {
                _ = stop.cancelled()=>return,
                cmd = commands.recv()=>match cmd {None=>return,Some(DesktopCommand::Refresh)=>break,Some(_)=>{}}
            }
        }
        startup_snapshot.revision += 1;
        startup_snapshot.error = None;
        snapshots.send_replace(Arc::new(startup_snapshot.clone()));
    };
    let (updates, mut incoming) = mpsc::channel(256);
    let (results, mut completed) = mpsc::channel(64);
    let outbox = match Outbox::open(&paths.root) {
        Ok(outbox) => outbox,
        Err(error) => {
            snapshots.send_replace(Arc::new(ChatSnapshot {
                error: Some(error.to_string()),
                ..Default::default()
            }));
            return;
        }
    };
    let work_stop = stop.child_token();
    let work_task = tokio::spawn(super::work::run(
        client.clone(),
        paths.root.clone(),
        super::work::unavailable_reason(&bootstrap, &paths.config),
        work_channels,
        work_stop.clone(),
    ));
    let initial_session = outbox
        .last_session
        .clone()
        .unwrap_or(bootstrap.default_session_id);
    let outgoing = outbox
        .requests
        .iter()
        .map(|(session, saved)| {
            (
                session.clone(),
                Outgoing {
                    request: saved.request.clone(),
                    state: SubmissionState {
                        message_id: saved.request.message_id.clone(),
                        draft_revision: saved.draft_revision,
                        canonical: saved.request.canonical_message.clone(),
                        accepted: saved.accepted,
                        retryable: true,
                        running: false,
                        error: Some(
                            "A previous message needs its saved receipt. Retry to check it.".into(),
                        ),
                    },
                    request_id: saved.request_id.clone(),
                    prepared: true,
                },
            )
        })
        .collect();
    let mut actor = Actor {
        outbox,
        client,
        snapshot: startup_snapshot,
        outgoing,
        connection: None,
        requests: tokio::task::JoinSet::new(),
        updates,
        results,
    };
    actor.switch(initial_session).await;
    loop {
        actor.snapshot.submission = actor
            .outgoing
            .get(&actor.snapshot.session_id)
            .map(|o| o.state.clone());
        actor.snapshot.revision += 1;
        snapshots.send_replace(Arc::new(actor.snapshot.clone()));
        tokio::select! {
            biased;
            _=stop.cancelled()=>break,
            Some(command)=commands.recv()=>actor.command(command).await,
            Some(result)=completed.recv()=>actor.result(result).await,
            Some(delivery)=incoming.recv()=>{actor.snapshot.receive(delivery);},
            Some(result)=actor.requests.join_next(),if !actor.requests.is_empty()=>{if let Err(error)=result {actor.snapshot.error=Some(format!("Request failed: {error}"));}},
            else=>break,
        }
    }
    if let Some(task) = actor.connection.take() {
        task.abort();
        let _ = task.await;
    }
    actor.requests.abort_all();
    while actor.requests.join_next().await.is_some() {}
    work_stop.cancel();
    let _ = work_task.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_command_queue_returns_a_retryable_error_without_losing_the_prior_actions() {
        let (tx, mut rx) = mpsc::channel(1);
        let (_, snapshot) = watch::channel(Arc::new(ChatSnapshot::default()));
        let handle = EngineHandle {
            inner: Arc::new(EngineInner {
                commands: tx,
                work: super::super::work::channel().0,
                snapshots: snapshot,
                stop: CancellationToken::new(),
                thread: Mutex::new(None),
            }),
        };
        handle.send(DesktopCommand::NewSession).unwrap();
        assert!(handle
            .send(DesktopCommand::Refresh)
            .unwrap_err()
            .contains("Try again"));
        assert!(matches!(rx.try_recv().unwrap(), DesktopCommand::NewSession));
        handle.send(DesktopCommand::Refresh).unwrap();
        assert!(matches!(rx.try_recv().unwrap(), DesktopCommand::Refresh));
    }

    #[test]
    fn headless_chat_preserves_new_input_while_retrying_a_previous_receipt() {
        use crate::transport::desktop::{app::chat, Section};
        use nsh_core::{element::Root, prelude::*};
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        #[component]
        fn ReceiptFixture() -> impl IntoElement {
            let snapshot = ChatSnapshot {
                session_id: "session".into(),
                generation: 3,
                revision: 1,
                connected: true,
                submission: Some(SubmissionState {
                    message_id: "previous".into(),
                    draft_revision: 7,
                    canonical: "原草稿".into(),
                    accepted: false,
                    retryable: true,
                    running: false,
                    error: Some("等待回执".into()),
                }),
                ..Default::default()
            };
            let (updates, snapshots) = watch::channel(Arc::new(snapshot));
            let (commands, mut events) = mpsc::channel(8);
            let engine = EngineHandle {
                inner: Arc::new(EngineInner {
                    commands,
                    work: super::super::work::channel().0,
                    snapshots,
                    stop: CancellationToken::new(),
                    thread: Mutex::new(None),
                }),
            };
            let observed = signal(String::new());
            let sending = updates.clone();
            spawn(async move {
                while let Some(command) = events.recv().await {
                    match command {
                        DesktopCommand::Retry {
                            session,
                            generation,
                        } => {
                            observed.set(format!("retry {session}@{generation}"));
                            sending.send_modify(|s| {
                                let snapshot = Arc::make_mut(s);
                                snapshot.submission.as_mut().unwrap().running = true;
                                snapshot.revision += 1;
                            });
                        }
                        DesktopCommand::Submit {
                            submission,
                            draft_revision,
                            ..
                        } => {
                            observed.set(format!(
                                "sent {}@{draft_revision}",
                                submission.canonical_message
                            ));
                        }
                        _ => {}
                    }
                }
            });
            let section = signal(Section::Chat);
            miumiu_ui::page()
                .child(chat(engine, section))
                .child(miumiu_ui::button("切到工作页", move || {
                    section.set(Section::Work)
                }))
                .child(miumiu_ui::button("回到聊天页", move || {
                    section.set(Section::Chat)
                }))
                .child(miumiu_ui::button("投递上一条回执", move || {
                    updates.send_modify(|s| {
                        let snapshot = Arc::make_mut(s);
                        let receipt = snapshot.submission.as_mut().unwrap();
                        receipt.accepted = true;
                        receipt.running = false;
                        receipt.error = None;
                        snapshot.revision += 1;
                    });
                }))
                .child(text(move || observed.get()))
        }
        let mut app = Headless::start(EngineConfig {
            viewport: size(px(960.), px(700.)),
            ..EngineConfig::new(Root::of::<ReceiptFixture>())
        })
        .unwrap();
        app.wait_for("text:原草稿").unwrap();
        app.press("重试 / 查回回执").unwrap();
        app.wait_for("retry session@3").unwrap();
        app.wait_for("停止").unwrap();
        app.type_text("label:给 MiuMiu 发消息", "改").unwrap();
        app.press("切到工作页").unwrap();
        app.wait_for_gone("label:给 MiuMiu 发消息", Duration::from_secs(2))
            .unwrap();
        app.press("投递上一条回执").unwrap();
        app.press("回到聊天页").unwrap();
        app.wait_for("发送").unwrap();
        app.submit("label:给 MiuMiu 发消息").unwrap();
        app.wait_for("sent 原草稿改@8").unwrap();
    }
}
