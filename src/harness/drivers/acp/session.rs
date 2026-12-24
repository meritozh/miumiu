//! One attempt over one connection to an ACP agent: `initialize`, a new or a
//! loaded session held to the agent's plan mode, then one prompt, read until
//! the agent ends its turn. It is written against any transport, so the
//! confined process and the scripted peer of the tests are its two adapters.
//!
//! The SDK's callbacks run in its dispatch loop, one message at a time, and
//! must not block: the notification callback only forwards each update into
//! an unbounded channel, and the permission callback answers at once. A
//! response is routed in the same loop, after every message the agent sent
//! before it, so once a request's response is in hand every update sent before
//! it is already in the channel.
use crate::harness::driver::{DriverEvent, DriverOutcome};
use agent_client_protocol::{self as acp, schema::ProtocolVersion, v1::schema as v1, Agent, Client, ConnectTo};
use anyhow::{bail, ensure, Context, Result};
use miumiu_contracts::harness::NativeBinding;
use std::{future::Future, path::Path, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep_until, Instant},
};
use tokio_util::sync::CancellationToken;

/// How long the agent has to answer each request before the prompt.
const SETUP_LIMIT: Duration = Duration::from_secs(30);
/// How long a cancelled prompt has to end before the connection is dropped.
const CANCEL_GRACE: Duration = Duration::from_secs(10);
/// The longest answer kept, as for every external answer.
const ANSWER_LIMIT: usize = 1024 * 1024;

/// What one attempt asks of the agent.
pub(super) struct Attempt<'a> {
    /// The session's working directory: canonical, outside every protected path.
    pub cwd: &'a Path,
    /// The agent's session mode for plan.
    pub plan: &'a str,
    /// The value of the agent's model option, if the entry sets one.
    pub model: Option<&'a str>,
    /// The session to load, if the agent can load one.
    pub resume: Option<&'a str>,
    /// The disclosed package, sent as one text block.
    pub prompt: &'a str,
    /// The native turn the attempt runs as, in the session it runs in.
    pub bind: &'a (dyn Fn(&str) -> NativeBinding + Send + Sync),
}

/// How the attempt ended, and the name and version the agent gave if it
/// answered `initialize` in protocol v1 (the SDK refuses any other).
pub(super) struct Ended {
    pub introduced: Option<String>,
    pub outcome: DriverOutcome,
}

/// How far the attempt got, which decides what a failure means: before the
/// prompt was sent the agent did nothing; after it, in plan, it changed
/// nothing; once it left plan, it may have.
#[derive(Default)]
struct Progress {
    introduced: Option<String>,
    prompted: bool,
    /// How the agent reported leaving plan, as `PlanSession::left` says it.
    left_plan: Option<String>,
}

impl Progress {
    fn failed(&self, reason: String) -> DriverOutcome {
        match (&self.left_plan, self.prompted) {
            (Some(left), _) => DriverOutcome::NeedsReconciliation { reason: format!("the agent left plan {left}: {reason}") },
            (None, false) => DriverOutcome::NotStarted { reason },
            (None, true) => DriverOutcome::Failed { reason },
        }
    }
}

/// Runs `attempt` over `transport`. The connection is closed when this
/// returns, and with it the agent's stdin.
pub(super) async fn run(
    transport: impl ConnectTo<Client> + 'static,
    attempt: &Attempt<'_>,
    stop: &CancellationToken,
    events: &mpsc::Sender<DriverEvent>,
) -> Ended {
    let (updates_in, mut updates) = mpsc::unbounded_channel::<v1::SessionNotification>();
    let client = Client
        .v1()
        .name("miumiu")
        .on_receive_notification(
            async move |update: v1::SessionNotification, _cx| {
                let _ = updates_in.send(update);
                Ok(())
            },
            acp::on_receive_notification!(),
        )
        .on_receive_request(
            async |request: v1::RequestPermissionRequest, responder, _cx| responder.respond(refusal(&request)),
            acp::on_receive_request!(),
        );
    let mut progress = Progress::default();
    let conversed = Box::pin(client.connect_with(transport, async |cx: acp::v1::ConnectionTo<Agent>| {
        Ok(converse(&cx, &mut updates, attempt, stop, events, &mut progress).await)
    }))
    .await;
    let outcome = match conversed {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => progress.failed(format!("{error:#}")),
        Err(error) => progress.failed(format!("ACP connection failed: {error}")),
    };
    Ended { introduced: progress.introduced, outcome }
}

/// Until step 25 gates what an agent asks to do, nothing it asks is allowed:
/// a plan attempt has nothing to ask for. `RejectOnce`, never a standing rule;
/// with no such option, the request is cancelled.
fn refusal(request: &v1::RequestPermissionRequest) -> v1::RequestPermissionResponse {
    let reject = request.options.iter().find(|option| option.kind == v1::PermissionOptionKind::RejectOnce);
    v1::RequestPermissionResponse::new(match reject {
        Some(option) => v1::RequestPermissionOutcome::Selected(v1::SelectedPermissionOutcome::new(option.option_id.clone())),
        None => v1::RequestPermissionOutcome::Cancelled,
    })
}

/// Awaits a request before the prompt, for at most `SETUP_LIMIT`: what the
/// agent answered, refusals included; none once the host asks the attempt
/// to stop.
async fn answer<T>(stop: &CancellationToken, what: &str, request: impl Future<Output = acp::Result<T>>) -> Result<Option<acp::Result<T>>> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(None),
        answered = tokio::time::timeout(SETUP_LIMIT, request) => {
            answered.map(Some).with_context(|| format!("the agent did not answer {what} within {} s", SETUP_LIMIT.as_secs()))
        }
    }
}

/// Awaits a request before the prompt as `answer` does, failing if the
/// agent refuses it.
async fn setup<T>(stop: &CancellationToken, what: &str, request: impl Future<Output = acp::Result<T>>) -> Result<Option<T>> {
    let Some(answered) = answer(stop, what, request).await? else {
        return Ok(None);
    };
    answered.map(Some).with_context(|| format!("the agent refused {what}"))
}

/// The answer of a step before the prompt, or out of the function with
/// `Ok(None)` once the host asks the attempt to stop.
macro_rules! or_stopped {
    ($setup:expr) => {
        match $setup? {
            Some(answered) => answered,
            None => return Ok(None),
        }
    };
}

async fn converse(
    cx: &acp::v1::ConnectionTo<Agent>,
    updates: &mut mpsc::UnboundedReceiver<v1::SessionNotification>,
    attempt: &Attempt<'_>,
    stop: &CancellationToken,
    events: &mpsc::Sender<DriverEvent>,
    progress: &mut Progress,
) -> Result<DriverOutcome> {
    match open(cx, updates, attempt, stop, progress).await? {
        Some(session) => prompt(cx, updates, &session, attempt, stop, events, progress).await,
        None => Ok(DriverOutcome::Cancelled),
    }
}

/// Initializes the connection and opens the attempt's session, loaded or
/// new, held to plan and set to the entry's model; none once the host asks
/// the attempt to stop.
async fn open<'a>(
    cx: &acp::v1::ConnectionTo<Agent>,
    updates: &mut mpsc::UnboundedReceiver<v1::SessionNotification>,
    attempt: &Attempt<'a>,
    stop: &CancellationToken,
    progress: &mut Progress,
) -> Result<Option<PlanSession<'a>>> {
    let initialize = v1::InitializeRequest::new(ProtocolVersion::V1).client_info(v1::Implementation::new("miumiu", env!("CARGO_PKG_VERSION")));
    let introduced = or_stopped!(setup(stop, "initialize", cx.send_request(initialize).block_task()).await);
    progress.introduced = Some(match &introduced.agent_info {
        Some(info) => format!("{} {}", info.name, info.version),
        None => "an unnamed ACP agent".into(),
    });

    let opened = match attempt.resume.filter(|_| introduced.agent_capabilities.load_session) {
        Some(id) => or_stopped!(load(cx, stop, id, attempt.cwd).await),
        None => or_stopped!(open_new(cx, stop, attempt.cwd).await),
    };
    // What the agent sent before the session's response belongs to no turn
    // of this attempt: a loaded session's history, replayed (R21), or chatter
    // from setting it up.
    while updates.try_recv().is_ok() {}
    let options = opened.options.unwrap_or_default();
    let held = or_stopped!(PlanSession::hold(cx, stop, opened.id, attempt.plan, opened.modes, &options).await);
    held.take_pending(updates)?;
    if let Some(model) = attempt.model {
        or_stopped!(held.select_model(cx, stop, model, &options).await);
        held.take_pending(updates)?;
    }
    Ok(Some(held))
}

/// A session the agent opened, and what it offers to set its mode and model.
struct Opened {
    id: v1::SessionId,
    modes: Option<v1::SessionModeState>,
    options: Option<Vec<v1::SessionConfigOption>>,
}

/// Loads the session `id` in `cwd`. An agent that refuses to (it no longer
/// has the session, say) opens a new one in its place: the disclosed
/// package carries the history. None once the host asks the attempt to stop.
async fn load(cx: &acp::v1::ConnectionTo<Agent>, stop: &CancellationToken, id: &str, cwd: &Path) -> Result<Option<Opened>> {
    let load = v1::LoadSessionRequest::new(id.to_owned(), cwd);
    let refused = match or_stopped!(answer(stop, "session/load", cx.send_request(load).block_task()).await) {
        Ok(loaded) => return Ok(Some(Opened { id: v1::SessionId::new(id.to_owned()), modes: loaded.modes, options: loaded.config_options })),
        // A connection that ended has no agent to open another session.
        Err(error) if acp::is_connection_terminated(&error) || acp::is_incoming_transport_closed(&error) => {
            return Err(error).context("the agent refused session/load");
        }
        Err(refused) => refused,
    };
    tracing::info!(session = id, "the agent refused session/load ({refused}); a new session takes its place");
    open_new(cx, stop, cwd).await.with_context(|| format!("a new session in place of the one the agent refused to load ({refused})"))
}

/// Opens a new session in `cwd`; none once the host asks the attempt to stop.
async fn open_new(cx: &acp::v1::ConnectionTo<Agent>, stop: &CancellationToken, cwd: &Path) -> Result<Option<Opened>> {
    let opened = or_stopped!(setup(stop, "session/new", cx.send_request(v1::NewSessionRequest::new(cwd)).block_task()).await);
    Ok(Some(Opened { id: opened.session_id, modes: opened.modes, options: opened.config_options }))
}

/// Sends the prompt and reads the agent's turn until it ends. Once the host
/// asks the attempt to stop, the answer outgrows its limit or the agent
/// leaves plan, the turn is cancelled, and the agent has `CANCEL_GRACE` to
/// end it.
async fn prompt(
    cx: &acp::v1::ConnectionTo<Agent>,
    updates: &mut mpsc::UnboundedReceiver<v1::SessionNotification>,
    held: &PlanSession<'_>,
    attempt: &Attempt<'_>,
    stop: &CancellationToken,
    events: &mpsc::Sender<DriverEvent>,
    progress: &mut Progress,
) -> Result<DriverOutcome> {
    let session = &held.id;
    let prompt = v1::PromptRequest::new(session.clone(), vec![v1::ContentBlock::Text(v1::TextContent::new(attempt.prompt))]);
    let answered = cx.send_request(prompt).block_task();
    progress.prompted = true;
    let binding = (attempt.bind)(&session.0);
    events.send(DriverEvent::Accepted { binding }).await.context("the host stopped listening")?;
    tokio::pin!(answered);
    let mut turn = Turn { held, answer: String::new(), oversized: false, left_plan: &mut progress.left_plan };
    let mut cancelled: Option<Instant> = None;
    let response = loop {
        let wants_stop = stop.is_cancelled() || turn.oversized || turn.left_plan.is_some();
        if wants_stop && cancelled.is_none() {
            cx.send_notification(v1::CancelNotification::new(session.clone())).context("cannot cancel the agent's turn")?;
            cancelled = Some(Instant::now() + CANCEL_GRACE);
        }
        tokio::select! {
            response = &mut answered => break Some(response),
            Some(update) = updates.recv() => turn.take(update, events).await?,
            _ = stop.cancelled(), if cancelled.is_none() => {}
            _ = sleep_until(cancelled.unwrap_or_else(Instant::now)), if cancelled.is_some() => break None,
        }
    };
    // Whatever the agent sent before its response is in the channel already.
    while let Ok(update) = updates.try_recv() {
        turn.take(update, events).await?;
    }
    let (answer, oversized) = (turn.answer, turn.oversized);
    let Some(response) = response else {
        let reason = format!("the agent did not end its turn within {} s of being cancelled", CANCEL_GRACE.as_secs());
        return Ok(match (&progress.left_plan, oversized) {
            (Some(_), _) => progress.failed(reason),
            (None, true) => DriverOutcome::Failed { reason: format!("the answer exceeds 1 MiB; {reason}") },
            // A plan attempt changed nothing, so its stop stands.
            (None, false) => DriverOutcome::Cancelled,
        });
    };
    let response = response.context("the agent's turn failed")?;
    if progress.left_plan.is_some() {
        return Ok(progress.failed(format!("its turn ended as {:?}", response.stop_reason)));
    }
    if oversized {
        return Ok(DriverOutcome::Failed { reason: "the answer exceeds 1 MiB".into() });
    }
    Ok(match response.stop_reason {
        v1::StopReason::EndTurn if answer.trim().is_empty() => DriverOutcome::Failed { reason: "the agent ended its turn without an answer".into() },
        v1::StopReason::EndTurn => DriverOutcome::Answered { text: answer, binding: (attempt.bind)(&session.0) },
        v1::StopReason::Cancelled => DriverOutcome::Cancelled,
        v1::StopReason::MaxTokens => DriverOutcome::Failed { reason: "the agent ran out of tokens".into() },
        v1::StopReason::MaxTurnRequests => DriverOutcome::Failed { reason: "the agent reached its limit of model requests".into() },
        v1::StopReason::Refusal => DriverOutcome::Failed { reason: "the agent refused the request".into() },
        other => DriverOutcome::Failed { reason: format!("the agent stopped for a reason MiuMiu does not know: {other:?}") },
    })
}

/// The session the attempt runs in, the agent's mode it is held to, and how.
struct PlanSession<'a> {
    id: v1::SessionId,
    plan: &'a str,
    hold: Hold,
}

/// Where the agent reports the session's mode: as its current session mode,
/// or as the value of its select option of this id.
enum Hold {
    Modes,
    Option(v1::SessionConfigId),
}

impl<'a> PlanSession<'a> {
    /// Sets the session `id` to `plan`, through its modes or else its mode
    /// option, and confirms it took: an agent that offers no plan mode, or
    /// keeps another, runs nothing. None once the host asks the attempt to stop.
    async fn hold(
        cx: &acp::v1::ConnectionTo<Agent>,
        stop: &CancellationToken,
        id: v1::SessionId,
        plan: &'a str,
        modes: Option<v1::SessionModeState>,
        options: &[v1::SessionConfigOption],
    ) -> Result<Option<Self>> {
        let hold = match modes {
            Some(modes) => {
                ensure!(modes.available_modes.iter().any(|mode| &*mode.id.0 == plan), "the agent offers no session mode `{plan}`");
                if &*modes.current_mode_id.0 != plan {
                    let set = v1::SetSessionModeRequest::new(id.clone(), plan.to_owned());
                    or_stopped!(setup(stop, "session/set_mode", cx.send_request(set).block_task()).await);
                }
                Hold::Modes
            }
            None => {
                let option = option_of(options, v1::SessionConfigOptionCategory::Mode, "mode").context("the agent offers no session modes, so it cannot be held to plan")?;
                or_stopped!(select(cx, stop, &id, option, plan).await);
                Hold::Option(option.id.clone())
            }
        };
        Ok(Some(Self { id, plan, hold }))
    }

    fn ours(&self, update: &v1::SessionNotification) -> bool {
        update.session_id == self.id
    }

    /// How `update` reports the agent left plan, if it does: a mode update
    /// naming another mode, or, when the session is held through a mode
    /// option, an update of the options in which that option is gone or set
    /// to another value. Agents send the options whenever any of them
    /// changes, so one still set to plan reports nothing.
    fn left(&self, update: &v1::SessionUpdate) -> Option<String> {
        let reported = match (update, &self.hold) {
            (v1::SessionUpdate::CurrentModeUpdate(mode), _) => &*mode.current_mode_id.0,
            (v1::SessionUpdate::ConfigOptionUpdate(options), Hold::Option(id)) => {
                let Some(mode) = options.config_options.iter().find(|option| option.id == *id).and_then(current) else {
                    return Some(format!("by no longer reporting its option `{id}`"));
                };
                mode
            }
            _ => return None,
        };
        (reported != self.plan).then(|| format!("for its mode `{reported}`"))
    }

    /// Sets the session's model option to `model`, and confirms it took.
    async fn select_model(&self, cx: &acp::v1::ConnectionTo<Agent>, stop: &CancellationToken, model: &str, options: &[v1::SessionConfigOption]) -> Result<Option<()>> {
        let option = option_of(options, v1::SessionConfigOptionCategory::Model, "model").context("the agent offers no model option")?;
        select(cx, stop, &self.id, option, model).await
    }

    /// Takes in what the agent sent while the session was being set up: it
    /// must not report leaving plan; the rest is dropped. A report sent
    /// before the agent answered the request that set plan counts too: the
    /// client cannot tell it from a change made after.
    fn take_pending(&self, updates: &mut mpsc::UnboundedReceiver<v1::SessionNotification>) -> Result<()> {
        while let Ok(update) = updates.try_recv() {
            if !self.ours(&update) {
                continue;
            }
            if let Some(left) = self.left(&update.update) {
                bail!("the agent left plan {left} before the prompt");
            }
        }
        Ok(())
    }
}

/// Sets the select option `option` of `session` to `value`, which it must
/// offer, and confirms the agent reports it set.
async fn select(cx: &acp::v1::ConnectionTo<Agent>, stop: &CancellationToken, session: &v1::SessionId, option: &v1::SessionConfigOption, value: &str) -> Result<Option<()>> {
    let id = &option.id;
    let v1::SessionConfigKind::Select(select) = &option.kind else {
        bail!("the agent's option `{id}` offers no values to choose from");
    };
    ensure!(values(select).any(|offered| offered == value), "the agent's option `{id}` offers no value `{value}`");
    if &*select.current_value.0 == value {
        return Ok(Some(()));
    }
    let set = v1::SetSessionConfigOptionRequest::new(session.clone(), id.clone(), v1::SessionConfigOptionValue::value_id(value.to_owned()));
    let set = or_stopped!(setup(stop, "session/set_config_option", cx.send_request(set).block_task()).await);
    let now = set.config_options.iter().find(|option| option.id == *id).and_then(current);
    ensure!(now == Some(value), "the agent kept its option `{id}` at {now:?}, not `{value}`");
    Ok(Some(()))
}

/// The value a select option is set to.
fn current(option: &v1::SessionConfigOption) -> Option<&str> {
    match &option.kind {
        v1::SessionConfigKind::Select(select) => Some(&*select.current_value.0),
        _ => None,
    }
}

/// The session's option of `category`, or else of id `id`.
fn option_of<'a>(options: &'a [v1::SessionConfigOption], category: v1::SessionConfigOptionCategory, id: &str) -> Option<&'a v1::SessionConfigOption> {
    options
        .iter()
        .find(|option| option.category.as_ref() == Some(&category))
        .or_else(|| options.iter().find(|option| &*option.id.0 == id))
}

fn values(select: &v1::SessionConfigSelect) -> impl Iterator<Item = &str> {
    let offered: Vec<&v1::SessionConfigSelectOption> = match &select.options {
        v1::SessionConfigSelectOptions::Ungrouped(options) => options.iter().collect(),
        v1::SessionConfigSelectOptions::Grouped(groups) => groups.iter().flat_map(|group| group.options.iter()).collect(),
        _ => Vec::new(),
    };
    offered.into_iter().map(|option| &*option.value.0)
}

/// The prompt's turn as the agent streams it.
struct Turn<'a> {
    held: &'a PlanSession<'a>,
    answer: String,
    oversized: bool,
    /// How the agent first reported leaving plan.
    left_plan: &'a mut Option<String>,
}

impl Turn<'_> {
    /// Adds the agent's text to the answer and to the turn's preview, and
    /// notes the agent leaving plan. Tool calls, plans, usage and the rest
    /// are left to step 25.
    async fn take(&mut self, update: v1::SessionNotification, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        if !self.held.ours(&update) {
            return Ok(());
        }
        if let Some(left) = self.held.left(&update.update) {
            self.left_plan.get_or_insert(left);
            return Ok(());
        }
        match update.update {
            v1::SessionUpdate::AgentMessageChunk(v1::ContentChunk { content: v1::ContentBlock::Text(text), .. }) => {
                if self.oversized || self.answer.len() + text.text.len() > ANSWER_LIMIT {
                    self.oversized = true;
                    return Ok(());
                }
                self.answer.push_str(&text.text);
                events.send(DriverEvent::Draft { text: text.text }).await.context("the host stopped listening")?;
            }
            other => tracing::trace!(update = ?std::mem::discriminant(&other), "ACP update not taken in"),
        }
        Ok(())
    }
}
