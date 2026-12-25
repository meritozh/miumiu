//! A scripted ACP agent on an in-memory duplex, the second adapter of
//! `Launch`: tests run attempts on the real driver and its real ACP client,
//! with no process behind them.
use crate::harness::drivers::agent_process::{Containment, Launch, Launched, Stop};
use agent_client_protocol::{self as acp, schema::ProtocolVersion, v1::schema as v1, Agent, ByteStreams};
use anyhow::Result;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// How the agent offers its session modes.
#[derive(Clone)]
pub(crate) enum Modes {
    /// As session modes: the current one and those it offers.
    Session { current: &'static str, offered: Vec<&'static str> },
    /// As select options of category `mode` and `model`.
    Options { mode: String, modes: Vec<&'static str>, model: String, models: Vec<&'static str> },
    None,
}

/// One request for permission the agent makes.
#[derive(Clone)]
pub(crate) struct Asking {
    /// What it reports of the tool call before it asks, in order.
    pub before: Vec<v1::SessionUpdate>,
    /// What the request says of the tool call.
    pub request: v1::ToolCallUpdate,
    /// The options it offers, in order.
    pub options: Vec<v1::PermissionOption>,
    /// What it reports of the tool call once answered, in order.
    pub after: Vec<v1::SessionUpdate>,
}

impl Asking {
    /// A request about the tool call `id` of `kind` on `paths`, offering
    /// every option, reported in full in the request itself.
    pub(crate) fn about(id: &str, kind: v1::ToolKind, paths: &[&std::path::Path]) -> Self {
        let locations = paths.iter().map(|path| v1::ToolCallLocation::new(path.to_path_buf())).collect::<Vec<_>>();
        let fields = v1::ToolCallUpdateFields::new().kind(kind).title(format!("{kind:?} {id}")).locations(locations);
        Self { before: Vec::new(), request: v1::ToolCallUpdate::new(id.to_owned(), fields), options: every_option(), after: Vec::new() }
    }
}

/// Options of `kinds`, in order, the one at `at` named `option-<at>`.
pub(crate) fn offering(kinds: &[v1::PermissionOptionKind]) -> Vec<v1::PermissionOption> {
    kinds.iter().enumerate().map(|(at, kind)| v1::PermissionOption::new(format!("option-{at}"), format!("{kind:?}"), *kind)).collect()
}

/// Every kind of option, the standing ones first.
pub(crate) fn every_option() -> Vec<v1::PermissionOption> {
    use v1::PermissionOptionKind::{AllowAlways, AllowOnce, RejectAlways, RejectOnce};
    offering(&[AllowAlways, AllowOnce, RejectOnce, RejectAlways])
}

/// What the agent does with one prompt.
#[derive(Clone)]
pub(crate) enum Prompted {
    /// Streams each chunk as the answer's text, then ends its turn so.
    Answer { chunks: Vec<&'static str>, stop: v1::StopReason },
    /// Makes each request in turn, waiting for each answer, then answers
    /// "asked". A request answered `Cancelled` ends its turn cancelled once
    /// the client cancels it, as the protocol has it.
    Ask(Vec<Asking>),
    /// Makes each request in turn as `Ask` does, but ends its turn with no
    /// answer at all once a request is refused, as agy 1.6.4 did.
    AskUntilRefused(Vec<Asking>),
    /// Sends each update, then answers "reported".
    Report(Vec<v1::SessionUpdate>),
    /// Reports the session in `mode`, the way it offers its modes, then
    /// ends its turn once cancelled.
    Widen(&'static str),
    /// Streams `chunk`, then ends its turn once cancelled.
    UntilCancelled { chunk: &'static str },
    /// Streams `chunk`, waits until the test notifies `release`, then ends
    /// its turn with `chunk` as its answer.
    Held { chunk: &'static str, release: Arc<Notify> },
    /// Never ends its turn, cancelled or not.
    Never,
}

/// The agent's behavior across the connections it is launched for.
pub(crate) struct Script {
    pub name: &'static str,
    pub load_session: bool,
    /// Whether it answers `session/load` with an error, as for a session it
    /// no longer has.
    pub refuses_load: bool,
    pub modes: Modes,
    /// What a loaded session replays as the agent's messages before `session/load` answers.
    pub replay: Vec<&'static str>,
    /// What each prompt does, in order, across connections.
    pub prompts: VecDeque<Prompted>,
    /// What the agent writes to stderr.
    pub stderr: &'static str,
}

impl Script {
    /// An agent offering `default`, `plan` and `auto` as session modes, able
    /// to load a session, that answers each of `prompts` in turn.
    pub(crate) fn answering(prompts: impl IntoIterator<Item = Prompted>) -> Self {
        Self {
            name: "scripted-agent",
            load_session: true,
            refuses_load: false,
            modes: Modes::Session { current: "default", offered: vec!["default", "plan", "auto"] },
            replay: Vec::new(),
            prompts: prompts.into_iter().collect(),
            stderr: "",
        }
    }
}

/// What the agent was asked, in order, across its connections.
#[derive(Default, Debug)]
pub(crate) struct Seen {
    pub new_sessions: Vec<PathBuf>,
    pub loaded: Vec<String>,
    pub modes_set: Vec<String>,
    pub options_set: Vec<(String, String)>,
    pub prompts: Vec<String>,
    pub cancels: usize,
    pub permissions: Vec<v1::RequestPermissionOutcome>,
    /// Connections that ended because the client closed its side.
    pub closed: usize,
}

/// The agent; its clones share its script and what it saw.
#[derive(Clone)]
pub(crate) struct ScriptedAgent {
    /// Holds the file the agent starts from: the driver keys what the agent
    /// said of itself by its stamp.
    _dir: Arc<tempfile::TempDir>,
    file: PathBuf,
    script: Arc<Mutex<Script>>,
    pub seen: Arc<Mutex<Seen>>,
}

impl ScriptedAgent {
    pub(crate) fn new(script: Script) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agent");
        std::fs::write(&file, "scripted agent").unwrap();
        Self { _dir: Arc::new(dir), file, script: Arc::new(Mutex::new(script)), seen: Arc::default() }
    }

    /// The file the agent starts from; replacing it installs another agent.
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }

    /// Plays `prompted` after the prompts it has left.
    pub(crate) fn then(&self, prompted: Prompted) {
        self.script.lock().unwrap().prompts.push_back(prompted);
    }

}

#[async_trait::async_trait]
impl Launch for ScriptedAgent {
    fn executable(&self) -> std::result::Result<&Path, &str> {
        Ok(&self.file)
    }

    /// An ACP agent always runs under MiuMiu's profile (D2).
    async fn launch(&self, _cwd: &Path, containment: Containment<'_>) -> Result<Launched> {
        assert!(matches!(containment, Containment::Profile(_)), "an ACP agent ran outside MiuMiu's profile");
        let (client, agent) = tokio::io::duplex(1 << 16);
        let (client_reads, client_writes) = tokio::io::split(client);
        let (agent_reads, agent_writes) = tokio::io::split(agent);
        let connection = Arc::new(Connection { script: self.script.clone(), seen: self.seen.clone(), cancelled: Notify::new() });
        let served = tokio::spawn(connection.serve(ByteStreams::new(agent_writes.compat_write(), agent_reads.compat())));
        let stderr = self.script.lock().unwrap().stderr;
        Ok(Launched { stdin: Box::new(client_writes.compat_write()), stdout: Box::new(client_reads.compat()), process: Box::new(Served { served, stderr }) })
    }
}

struct Served {
    served: tokio::task::JoinHandle<()>,
    stderr: &'static str,
}

#[async_trait::async_trait]
impl Stop for Served {
    async fn stop(self: Box<Self>) -> String {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.served).await;
        self.stderr.into()
    }
}

/// One connection's view of the agent.
struct Connection {
    script: Arc<Mutex<Script>>,
    seen: Arc<Mutex<Seen>>,
    cancelled: Notify,
}

fn chunk(session: &v1::SessionId, text: &str) -> v1::SessionNotification {
    let content = v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(text)));
    v1::SessionNotification::new(session.clone(), v1::SessionUpdate::AgentMessageChunk(content))
}

fn mode_update(session: &v1::SessionId, mode: impl Into<v1::SessionModeId>) -> v1::SessionNotification {
    v1::SessionNotification::new(session.clone(), v1::SessionUpdate::CurrentModeUpdate(v1::CurrentModeUpdate::new(mode)))
}

fn options_update(session: &v1::SessionId, options: Vec<v1::SessionConfigOption>) -> v1::SessionNotification {
    v1::SessionNotification::new(session.clone(), v1::SessionUpdate::ConfigOptionUpdate(v1::ConfigOptionUpdate::new(options)))
}

/// What a session response carries of `modes`.
fn offered(modes: &Modes) -> (Option<v1::SessionModeState>, Option<Vec<v1::SessionConfigOption>>) {
    let select = |id: &str, category, current: &str, values: &[&str]| {
        let options: Vec<_> = values.iter().map(|value| v1::SessionConfigSelectOption::new(value.to_string(), value.to_string())).collect();
        v1::SessionConfigOption::select(id.to_owned(), id.to_owned(), current.to_owned(), options).category(category)
    };
    match modes {
        Modes::Session { current, offered } => {
            let offered = offered.iter().map(|id| v1::SessionMode::new(id.to_string(), id.to_string())).collect();
            (Some(v1::SessionModeState::new(current.to_string(), offered)), None)
        }
        Modes::Options { mode, modes, model, models } => (
            None,
            Some(vec![select("mode", v1::SessionConfigOptionCategory::Mode, mode, modes), select("model", v1::SessionConfigOptionCategory::Model, model, models)]),
        ),
        Modes::None => (None, None),
    }
}

impl Connection {
    /// Serves the connection as the script says until the client closes its side.
    async fn serve(self: Arc<Self>, transport: ByteStreams<impl futures::AsyncWrite + Send + 'static, impl futures::AsyncRead + Send + 'static>) {
        let peer = || self.clone();
        let agent = Agent
            .v1()
            .on_receive_request(
                {
                    let peer = peer();
                    async move |_: v1::InitializeRequest, responder, _cx| {
                        let (name, load_session) = {
                            let script = peer.script.lock().unwrap();
                            (script.name, script.load_session)
                        };
                        let capabilities = v1::AgentCapabilities::new().load_session(load_session);
                        responder.respond(v1::InitializeResponse::new(ProtocolVersion::V1).agent_capabilities(capabilities).agent_info(v1::Implementation::new(name, "1.0")))
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                {
                    let peer = peer();
                    async move |request: v1::NewSessionRequest, responder, _cx| {
                        let number = {
                            let mut seen = peer.seen.lock().unwrap();
                            seen.new_sessions.push(request.cwd.clone());
                            seen.new_sessions.len()
                        };
                        let (modes, options) = offered(&peer.script.lock().unwrap().modes);
                        responder.respond(v1::NewSessionResponse::new(format!("session-{number}")).modes(modes).config_options(options))
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                {
                    let peer = peer();
                    async move |request: v1::LoadSessionRequest, responder, cx| {
                        peer.seen.lock().unwrap().loaded.push(request.session_id.to_string());
                        let (refuses, replay, (modes, options)) = {
                            let script = peer.script.lock().unwrap();
                            (script.refuses_load, script.replay.clone(), offered(&script.modes))
                        };
                        if refuses {
                            return responder.respond_with_error(acp::Error::new(acp::ErrorCode::RESOURCE_NOT_FOUND, "no such session"));
                        }
                        for text in replay {
                            cx.send_notification(chunk(&request.session_id, text))?;
                        }
                        responder.respond(v1::LoadSessionResponse::new().modes(modes).config_options(options))
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                {
                    let peer = peer();
                    async move |request: v1::SetSessionModeRequest, responder, cx| {
                        peer.seen.lock().unwrap().modes_set.push(request.mode_id.to_string());
                        cx.send_notification(mode_update(&request.session_id, request.mode_id.clone()))?;
                        responder.respond(v1::SetSessionModeResponse::new())
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                {
                    let peer = peer();
                    async move |request: v1::SetSessionConfigOptionRequest, responder, cx| {
                        let value = request.value.as_value_id().map(ToString::to_string).unwrap_or_default();
                        peer.seen.lock().unwrap().options_set.push((request.config_id.to_string(), value.clone()));
                        let options = {
                            let mut script = peer.script.lock().unwrap();
                            if let Modes::Options { mode, model, .. } = &mut script.modes {
                                *if &*request.config_id.0 == "mode" { mode } else { model } = value;
                            }
                            offered(&script.modes).1.unwrap_or_default()
                        };
                        cx.send_notification(options_update(&request.session_id, options.clone()))?;
                        responder.respond(v1::SetSessionConfigOptionResponse::new(options))
                    }
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                {
                    let peer = peer();
                    async move |request: v1::PromptRequest, responder, cx| peer.prompted(request, responder, cx)
                },
                acp::on_receive_request!(),
            )
            .on_receive_notification(
                {
                    let peer = peer();
                    async move |_: v1::CancelNotification, _cx| {
                        peer.seen.lock().unwrap().cancels += 1;
                        peer.cancelled.notify_one();
                        Ok(())
                    }
                },
                acp::on_receive_notification!(),
            );
        if agent.connect_to(transport).await.is_ok() {
            self.seen.lock().unwrap().closed += 1;
        }
    }

    /// Plays the script's next prompt. What waits on the client runs in a
    /// task of its own, so the agent's dispatch loop goes on.
    fn prompted(self: &Arc<Self>, request: v1::PromptRequest, responder: acp::v1::Responder<v1::PromptResponse>, cx: acp::v1::ConnectionTo<acp::Client>) -> acp::Result<()> {
        let text = match request.prompt.first() {
            Some(v1::ContentBlock::Text(text)) => text.text.clone(),
            _ => String::new(),
        };
        self.seen.lock().unwrap().prompts.push(text);
        let prompted = self.script.lock().unwrap().prompts.pop_front().expect("the script has a prompt left");
        let session = request.session_id;
        let quits_when_refused = matches!(prompted, Prompted::AskUntilRefused(_));
        let peer = self.clone();
        let once_cancelled = |responder: acp::v1::Responder<v1::PromptResponse>| async move {
            peer.cancelled.notified().await;
            responder.respond(v1::PromptResponse::new(v1::StopReason::Cancelled))
        };
        match prompted {
            Prompted::Answer { chunks, stop } => {
                for text in chunks {
                    cx.send_notification(chunk(&session, text))?;
                }
                responder.respond(v1::PromptResponse::new(stop))
            }
            Prompted::Ask(requests) | Prompted::AskUntilRefused(requests) => {
                use v1::PermissionOptionKind::{RejectAlways, RejectOnce};
                let (asking, peer) = (cx.clone(), self.clone());
                cx.spawn(async move {
                    for Asking { before, request, options, after } in requests {
                        for update in before {
                            asking.send_notification(v1::SessionNotification::new(session.clone(), update))?;
                        }
                        let refusing: Vec<_> = options.iter().filter(|option| matches!(option.kind, RejectOnce | RejectAlways)).map(|option| option.option_id.clone()).collect();
                        let answered = asking.send_request(v1::RequestPermissionRequest::new(session.clone(), request, options)).block_task().await?;
                        let cancelled = answered.outcome == v1::RequestPermissionOutcome::Cancelled;
                        let refused = matches!(&answered.outcome, v1::RequestPermissionOutcome::Selected(picked) if refusing.contains(&picked.option_id));
                        peer.seen.lock().unwrap().permissions.push(answered.outcome);
                        for update in after {
                            asking.send_notification(v1::SessionNotification::new(session.clone(), update))?;
                        }
                        if cancelled {
                            peer.cancelled.notified().await;
                            return responder.respond(v1::PromptResponse::new(v1::StopReason::Cancelled));
                        }
                        if refused && quits_when_refused {
                            return responder.respond(v1::PromptResponse::new(v1::StopReason::EndTurn));
                        }
                    }
                    asking.send_notification(chunk(&session, "asked"))?;
                    responder.respond(v1::PromptResponse::new(v1::StopReason::EndTurn))
                })
            }
            Prompted::Report(updates) => {
                for update in updates {
                    cx.send_notification(v1::SessionNotification::new(session.clone(), update))?;
                }
                cx.send_notification(chunk(&session, "reported"))?;
                responder.respond(v1::PromptResponse::new(v1::StopReason::EndTurn))
            }
            Prompted::Widen(mode) => {
                cx.send_notification(self.leaving(&session, mode))?;
                cx.spawn(once_cancelled(responder))
            }
            Prompted::UntilCancelled { chunk: text } => {
                cx.send_notification(chunk(&session, text))?;
                cx.spawn(once_cancelled(responder))
            }
            Prompted::Held { chunk: text, release } => {
                cx.send_notification(chunk(&session, text))?;
                cx.spawn(async move {
                    release.notified().await;
                    responder.respond(v1::PromptResponse::new(v1::StopReason::EndTurn))
                })
            }
            Prompted::Never => cx.spawn(async move {
                std::future::pending::<()>().await;
                drop(responder);
                Ok(())
            }),
        }
    }

    /// The update reporting the session in `mode`: a mode update, or the
    /// options with the mode option set to it.
    fn leaving(&self, session: &v1::SessionId, mode: &str) -> v1::SessionNotification {
        let mut script = self.script.lock().unwrap();
        let Modes::Options { mode: current, .. } = &mut script.modes else {
            return mode_update(session, mode.to_owned());
        };
        *current = mode.to_owned();
        options_update(session, offered(&script.modes).1.unwrap_or_default())
    }
}
