//! Scripted in-process ACP v2 backend for offline driver and host tests.
use super::launch::Connect;
use miumiu_core::permission::ModeRow;
use acp_core::{
    acp::{self, Client, DynConnectTo},
    schema as v2, AgentBackend, BackendAgent, SessionContext,
};
use anyhow::Result;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

/// How the agent offers its session modes.
#[derive(Clone)]
pub(crate) enum Modes {
    /// As session modes: the current one and those it offers.
    Session {
        current: &'static str,
        offered: Vec<&'static str>,
    },
    /// As select options of category `mode` and `model`.
    Options {
        mode: String,
        modes: Vec<&'static str>,
        model: String,
        models: Vec<&'static str>,
    },
    None,
}

/// One request for permission the agent makes.
#[derive(Clone)]
pub(crate) struct Asking {
    /// What it reports of the tool call before it asks, in order.
    pub before: Vec<v2::SessionUpdate>,
    /// What the request says of the tool call.
    pub request: v2::RequestPermissionSubject,
    /// The options it offers, in order.
    pub options: Vec<v2::PermissionOption>,
    /// What it reports of the tool call once answered, in order.
    pub after: Vec<v2::SessionUpdate>,
}

impl Asking {
    /// A request about the tool call `id` of `kind` on `paths`, offering
    /// every option, reported in full in the request itself.
    pub(crate) fn about(id: &str, kind: v2::ToolKind, paths: &[&std::path::Path]) -> Self {
        let locations = paths
            .iter()
            .map(|path| v2::ToolCallLocation::new(path.to_path_buf()))
            .collect::<Vec<_>>();
        let fields = v2::ToolCallUpdate::new(id.to_owned())
            .kind(kind.clone())
            .title(format!("{kind:?} {id}"))
            .locations(locations);
        Self {
            before: Vec::new(),
            request: fields.into(),
            options: every_option(),
            after: Vec::new(),
        }
    }
}

/// Options of `kinds`, in order, the one at `at` named `option-<at>`.
pub(crate) fn offering(kinds: &[v2::PermissionOptionKind]) -> Vec<v2::PermissionOption> {
    kinds
        .iter()
        .enumerate()
        .map(|(at, kind)| v2::PermissionOption::new(format!("option-{at}"), format!("{kind:?}"), kind.clone()))
        .collect()
}

/// Every kind of option, the standing ones first.
pub(crate) fn every_option() -> Vec<v2::PermissionOption> {
    use v2::PermissionOptionKind::{AllowAlways, AllowOnce, RejectAlways, RejectOnce};
    offering(&[AllowAlways, AllowOnce, RejectOnce, RejectAlways])
}

/// What the agent does with one prompt.
#[derive(Clone)]
pub(crate) enum Prompted {
    /// Streams each chunk as the answer's text, then ends its turn so.
    Answer {
        chunks: Vec<&'static str>,
        stop: v2::StopReason,
    },
    /// Makes each request in turn, waiting for each answer, then answers
    /// "asked". A request answered `Cancelled` ends its turn cancelled once
    /// the client cancels it, as the protocol has it.
    Ask(Vec<Asking>),
    AskTogether(Vec<Asking>),
    /// Makes each request in turn as `Ask` does, but ends its turn with no
    /// answer at all once a request is refused, as agy 1.6.4 did.
    AskUntilRefused(Vec<Asking>),
    /// Sends each update, then answers "reported".
    Report(Vec<v2::SessionUpdate>),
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
    /// Whether it answers `session/resume` with an error, as for a session it
    /// no longer has.
    pub refuses_load: bool,
    pub refuses_prompt: bool,
    pub modes: Modes,
    pub options: Vec<v2::SessionConfigOption>,
    /// What a loaded session replays as the agent's messages before `session/resume` answers.
    pub replay: Vec<&'static str>,
    /// What each prompt does, in order, across connections.
    pub prompts: VecDeque<Prompted>,
}

impl Script {
    /// An agent offering `default`, `plan` and `auto` as session modes, able
    /// to load a session, that answers each of `prompts` in turn.
    pub(crate) fn answering(prompts: impl IntoIterator<Item = Prompted>) -> Self {
        Self {
            name: "scripted-agent",
            refuses_load: false,
            refuses_prompt: false,
            modes: Modes::Session {
                current: "default",
                offered: vec!["default", "plan", "auto"],
            },
            options: Vec::new(),
            replay: Vec::new(),
            prompts: prompts.into_iter().collect(),
        }
    }
}

/// What the agent was asked, in order, across its connections.
#[derive(Default, Debug)]
pub(crate) struct Seen {
    pub new_sessions: Vec<PathBuf>,
    pub mcp_counts: Vec<usize>,
    pub keys: Vec<Option<String>>,
    pub loaded: Vec<String>,
    pub modes_set: Vec<String>,
    pub options_set: Vec<(String, String)>,
    pub prompts: Vec<String>,
    pub cancels: usize,
    pub permissions: Vec<v2::RequestPermissionOutcome>,
    /// Connections that ended because the client closed its side.
    pub closed: usize,
}

/// The agent; its clones share its script and what it saw.
#[derive(Clone)]
pub(crate) struct ScriptedConnector {
    /// Holds the file the agent starts from: the driver keys what the agent
    /// said of itself by its stamp.
    _dir: Arc<tempfile::TempDir>,
    file: PathBuf,
    script: Arc<Mutex<Script>>,
    pub seen: Arc<Mutex<Seen>>,
}

impl ScriptedConnector {
    pub(crate) fn new(script: Script) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agent");
        std::fs::write(&file, "scripted agent").unwrap();
        Self {
            _dir: Arc::new(dir),
            file,
            script: Arc::new(Mutex::new(script)),
            seen: Arc::default(),
        }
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

impl Connect for ScriptedConnector {
    fn executable(&self) -> Result<&Path> {
        Ok(&self.file)
    }
    fn connect(&self, _: &Path, _: ModeRow, _: acp_core::PermissionMode) -> Result<DynConnectTo<Client>> {
        let script = self.script.lock().unwrap();
        let mut options = offered(&script.modes);
        options.extend_from_slice(&script.options);
        Ok(DynConnectTo::new(BackendAgent::new(ScriptedBackend {
            agent: self.clone(),
            cancelled: Notify::new(),
            options: Mutex::new(options),
        })))
    }
}

struct ScriptedBackend {
    agent: ScriptedConnector,
    cancelled: Notify,
    options: Mutex<Vec<v2::SessionConfigOption>>,
}

pub(super) fn offered(modes: &Modes) -> Vec<v2::SessionConfigOption> {
    let select = |id: &str, category, current: &str, values: &[&str]| {
        let options: Vec<_> = values
            .iter()
            .map(|value| v2::SessionConfigSelectOption::new(value.to_string(), value.to_string()))
            .collect();
        v2::SessionConfigOption::select(id.to_owned(), id.to_owned(), current.to_owned(), options).category(category)
    };
    use v2::SessionConfigOptionCategory::{Mode, Model};
    match modes {
        Modes::Session { current, offered } => vec![select("mode", Mode, current, offered)],
        Modes::Options {
            mode,
            modes,
            model,
            models,
        } => vec![select("mode", Mode, mode, modes), select("model", Model, model, models)],
        Modes::None => vec![],
    }
}

impl ScriptedBackend {
    fn change(&self, id: &str, value: v2::SessionConfigOptionValue) -> Vec<v2::SessionConfigOption> {
        let mut options = self.options.lock().unwrap();
        let option = options.iter_mut().find(|o| &*o.config_id.0 == id).unwrap();
        match (&mut option.kind, value) {
            (v2::SessionConfigKind::Select(select), v2::SessionConfigOptionValue::Id { value }) => {
                select.current_value = value;
            }
            (v2::SessionConfigKind::Boolean(toggle), v2::SessionConfigOptionValue::Boolean { value }) => {
                toggle.current_value = value;
            }
            _ => panic!("wrong value for option {id}"),
        }
        options.clone()
    }

    async fn ask(
        &self,
        session: &v2::SessionId,
        cx: &SessionContext,
        asking: Asking,
    ) -> acp::Result<v2::RequestPermissionOutcome> {
        for update in asking.before {
            cx.send_update(session, update)?;
        }
        let request = v2::RequestPermissionRequest::new(session.clone(), "tool", asking.options).subject(asking.request);
        let response = cx.request_permission(request).await?;
        self.agent.seen.lock().unwrap().permissions.push(response.outcome.clone());
        for update in asking.after {
            cx.send_update(session, update)?;
        }
        Ok(response.outcome)
    }
}

#[async_trait::async_trait]
impl AgentBackend for ScriptedBackend {
    fn info(&self) -> v2::Implementation {
        v2::Implementation::new(self.agent.script.lock().unwrap().name, "1.0")
    }

    async fn shutdown(&self) {
        self.agent.seen.lock().unwrap().closed += 1;
    }

    async fn new_session(&self, req: v2::NewSessionRequest, _: SessionContext) -> acp::Result<v2::NewSessionResponse> {
        let mut seen = self.agent.seen.lock().unwrap();
        seen.mcp_counts.push(req.mcp_servers.len());
        seen.new_sessions.push(req.cwd.into_inner());
        Ok(v2::NewSessionResponse::new(format!("session-{}", seen.new_sessions.len()))
            .config_options(self.options.lock().unwrap().clone()))
    }

    async fn resume_session(&self, req: v2::ResumeSessionRequest, cx: SessionContext) -> acp::Result<v2::ResumeSessionResponse> {
        {
            let mut seen = self.agent.seen.lock().unwrap();
            seen.loaded.push(req.session_id.to_string());
            seen.mcp_counts.push(req.mcp_servers.len());
        }
        let script = self.agent.script.lock().unwrap();
        if script.refuses_load {
            return Err(acp::Error::invalid_params().data("no such session"));
        }
        for text in &script.replay {
            cx.send_text_chunk(&req.session_id, *text)?;
        }
        Ok(v2::ResumeSessionResponse::new().config_options(self.options.lock().unwrap().clone()))
    }

    async fn set_config_option(
        &self,
        req: v2::SetSessionConfigOptionRequest,
        cx: SessionContext,
    ) -> acp::Result<v2::SetSessionConfigOptionResponse> {
        let value = match &req.value {
            v2::SessionConfigOptionValue::Id { value } => value.to_string(),
            v2::SessionConfigOptionValue::Boolean { value } => value.to_string(),
            _ => panic!("unexpected option value"),
        };
        let mut seen = self.agent.seen.lock().unwrap();
        if &*req.config_id.0 == "mode" {
            seen.modes_set.push(value.clone());
        }
        seen.options_set.push((req.config_id.to_string(), value));
        let options = self.change(&req.config_id.0, req.value);
        cx.send_config_options(&req.session_id, options.clone())?;
        Ok(v2::SetSessionConfigOptionResponse::new(options))
    }

    async fn cancel(&self, _: v2::CancelSessionNotification) -> acp::Result<()> {
        self.agent.seen.lock().unwrap().cancels += 1;
        self.cancelled.notify_one();
        Ok(())
    }

    fn validate_prompt(&self, _: &v2::PromptRequest) -> acp::Result<()> {
        if self.agent.script.lock().unwrap().refuses_prompt {
            return Err(acp::Error::invalid_params().data("prompt refused"));
        }
        Ok(())
    }

    async fn prompt(&self, req: v2::PromptRequest, cx: SessionContext) -> acp::Result<v2::StopReason> {
        {
            let mut seen = self.agent.seen.lock().unwrap();
            seen.keys.push(req.idempotency_key.as_ref().map(ToString::to_string));
            seen.prompts.push(acp_core::flatten_content_blocks(&req.prompt));
        }
        let prompted = self
            .agent
            .script
            .lock()
            .unwrap()
            .prompts
            .pop_front()
            .expect("the script has a prompt left");
        let session = req.session_id;
        let quits = matches!(prompted, Prompted::AskUntilRefused(_));
        match prompted {
            Prompted::Answer { chunks, stop } => {
                for text in chunks {
                    cx.send_text_chunk(&session, text)?;
                }
                return Ok(stop);
            }
            Prompted::Ask(requests) | Prompted::AskUntilRefused(requests) => {
                for asking in requests {
                    let reject = asking
                        .options
                        .iter()
                        .find(|o| o.kind == v2::PermissionOptionKind::RejectOnce)
                        .map(|o| o.option_id.clone());
                    let outcome = self.ask(&session, &cx, asking).await?;
                    if matches!(outcome, v2::RequestPermissionOutcome::Cancelled(_)) {
                        self.cancelled.notified().await;
                        return Ok(v2::StopReason::Cancelled);
                    }
                    if quits
                        && matches!(outcome, v2::RequestPermissionOutcome::Selected(s) if Some(&s.option_id) == reject.as_ref())
                    {
                        return Ok(v2::StopReason::EndTurn);
                    }
                }
                cx.send_text_chunk(&session, "asked")?;
            }
            Prompted::AskTogether(requests) => {
                futures::future::try_join_all(
                    requests.into_iter().map(|asking| self.ask(&session, &cx, asking)),
                ).await?;
                cx.send_text_chunk(&session, "asked")?;
            }
            Prompted::Report(updates) => {
                for update in updates {
                    cx.send_update(&session, update)?;
                }
                cx.send_text_chunk(&session, "reported")?;
            }
            Prompted::Widen(mode) => {
                cx.send_config_options(&session, self.change("mode", v2::SessionConfigOptionValue::id(mode)))?;
                self.cancelled.notified().await;
            }
            Prompted::UntilCancelled { chunk } => {
                cx.send_text_chunk(&session, chunk)?;
                self.cancelled.notified().await;
            }
            Prompted::Held { chunk, release } => {
                cx.send_text_chunk(&session, chunk)?;
                release.notified().await;
            }
            Prompted::Never => return std::future::pending().await,
        }
        Ok(v2::StopReason::EndTurn)
    }
}
