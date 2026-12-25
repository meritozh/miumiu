//! One attempt over one connection to an ACP agent: `initialize`, a new or a
//! loaded session held to the agent's session mode for the attempt's mode,
//! then one prompt, read until the agent ends its turn. It is written against
//! any transport, so the confined process and the scripted peer of the tests
//! are its two adapters.
//!
//! The SDK's callbacks run in its dispatch loop, one message at a time, and
//! must not block: both only forward what they get, each update and each
//! permission request with its responder, into one unbounded channel, in the
//! order the agent sent them. A response is routed in the same loop, after
//! every message the agent sent before it, so once a request's response is in
//! hand everything sent before it is already in the channel.
use super::calls::{self, Calls, Responder};
use crate::harness::{
    driver::{DriverEvent, DriverOutcome, Verdict},
    permission::{Jail, ModeRow, Reach},
};
use agent_client_protocol::{self as acp, schema::ProtocolVersion, v1::schema as v1, Agent, Client, ConnectTo};
use anyhow::{bail, ensure, Context, Result};
use miumiu_contracts::{
    harness::NativeBinding,
    permission::{EffectiveMode, RuntimeMode},
};
use plugin_config::AcpModes;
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
    /// The driver's id, which names the agent in what a request is about.
    pub agent: &'a str,
    /// The host's id of the attempt: what a request that does not say what
    /// it acts on is about, with the request's own id.
    pub attempt_id: &'a str,
    /// The session's working directory: canonical, outside every protected path.
    pub cwd: &'a Path,
    /// The agent's session mode for each of MiuMiu's modes.
    pub modes: &'a AcpModes,
    /// The mode the attempt runs at; the entry maps it to a session mode.
    pub mode: EffectiveMode,
    /// What the call's features let the agent do beyond reading.
    pub reach: Reach,
    /// Where an edit runs without asking at auto-accept-edits.
    pub jail: Jail<'a>,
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
/// nothing; at any other mode, or once it widened its mode, it may have.
#[derive(Default)]
struct Progress {
    introduced: Option<String>,
    prompted: bool,
    /// Whether the session runs at a mode that lets the agent change things.
    may_write: bool,
    /// How the agent reported widening its mode, as `HeldSession::widened`
    /// says it.
    widened: Option<String>,
}

impl Progress {
    /// The outcome of an attempt that failed with `reason`.
    fn failed(&self, reason: String) -> DriverOutcome {
        match (&self.widened, self.prompted) {
            (Some(widened), _) => DriverOutcome::NeedsReconciliation { reason: format!("{widened}: {reason}") },
            (None, false) => DriverOutcome::NotStarted { reason },
            (None, true) if self.may_write => DriverOutcome::NeedsReconciliation { reason: format!("the agent may have changed things: {reason}") },
            (None, true) => DriverOutcome::Failed { reason },
        }
    }
}

/// What the agent sends the client, in the order it sent it.
enum Incoming {
    Update(v1::SessionNotification),
    Permission(v1::RequestPermissionRequest, Responder),
}

/// Runs `attempt` over `transport`. The connection is closed when this
/// returns, and with it the agent's stdin.
pub(super) async fn run(
    transport: impl ConnectTo<Client> + 'static,
    attempt: &Attempt<'_>,
    stop: &CancellationToken,
    events: &mpsc::Sender<DriverEvent>,
) -> Ended {
    let (incoming_in, mut updates) = mpsc::unbounded_channel::<Incoming>();
    let requests_in = incoming_in.clone();
    let client = Client
        .v1()
        .name("miumiu")
        .on_receive_notification(
            async move |update: v1::SessionNotification, _cx| {
                let _ = incoming_in.send(Incoming::Update(update));
                Ok(())
            },
            acp::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: v1::RequestPermissionRequest, responder, _cx| {
                // Gone only once the attempt ended: the request goes unheard.
                if let Err(mpsc::error::SendError(Incoming::Permission(request, responder))) = requests_in.send(Incoming::Permission(request, responder)) {
                    calls::answer(responder, &request.options, Verdict::Cancel);
                }
                Ok(())
            },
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
    updates: &mut mpsc::UnboundedReceiver<Incoming>,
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
/// new, held to the session mode for the attempt's mode and set to the
/// entry's model; none once the host asks the attempt to stop.
async fn open<'a>(
    cx: &acp::v1::ConnectionTo<Agent>,
    updates: &mut mpsc::UnboundedReceiver<Incoming>,
    attempt: &'a Attempt<'a>,
    stop: &CancellationToken,
    progress: &mut Progress,
) -> Result<Option<HeldSession<'a>>> {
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
    drop_pending(updates);
    let options = opened.options.unwrap_or_default();
    let held = or_stopped!(HeldSession::hold(cx, stop, opened.id, attempt, opened.modes, &options).await);
    progress.may_write = ModeRow::of(&held.judged) != ModeRow::Plan;
    held.take_pending(updates)?;
    if let Some(model) = attempt.model {
        or_stopped!(held.select_model(cx, stop, model, &options).await);
        held.take_pending(updates)?;
    }
    Ok(Some(held))
}

/// Drops what the agent sent while the session was being opened; a
/// permission it asked for meanwhile, with no turn to ask in, is cancelled.
fn drop_pending(updates: &mut mpsc::UnboundedReceiver<Incoming>) {
    while let Ok(incoming) = updates.try_recv() {
        if let Incoming::Permission(request, responder) = incoming {
            calls::answer(responder, &request.options, Verdict::Cancel);
        }
    }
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

/// Sends the prompt and reads the agent's turn until it ends, answering
/// what it asks permission for. Once the host asks the attempt to stop, a
/// request is answered `Cancelled` (the owner cancelled it, or the agent
/// offered no option to answer it once), the answer outgrows its limit or
/// the agent widens its mode, every request it waits on is answered
/// `Cancelled`, the turn is cancelled, and the agent has `CANCEL_GRACE` to
/// end it.
async fn prompt(
    cx: &acp::v1::ConnectionTo<Agent>,
    updates: &mut mpsc::UnboundedReceiver<Incoming>,
    held: &HeldSession<'_>,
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
    let mut turn = Turn {
        held,
        answer: String::new(),
        oversized: false,
        widened: &mut progress.widened,
        calls: Calls::new(attempt, held.judged, session),
        context: None,
    };
    let mut cancelled: Option<Instant> = None;
    let response = loop {
        let wants_stop = stop.is_cancelled() || turn.oversized || turn.widened.is_some() || turn.calls.cancels_turn();
        if wants_stop && cancelled.is_none() {
            turn.calls.cancel();
            cx.send_notification(v1::CancelNotification::new(session.clone())).context("cannot cancel the agent's turn")?;
            cancelled = Some(Instant::now() + CANCEL_GRACE);
        }
        tokio::select! {
            response = &mut answered => break Some(response),
            Some(incoming) = updates.recv() => turn.take(incoming, events).await?,
            (id, verdict) = turn.calls.verdict() => turn.calls.answer(&id, verdict),
            _ = stop.cancelled(), if cancelled.is_none() => {}
            _ = sleep_until(cancelled.unwrap_or_else(Instant::now)), if cancelled.is_some() => break None,
        }
    };
    // Whatever the agent sent before its response is in the channel
    // already; once the turn is over, nothing it asks can be granted.
    turn.calls.cancel();
    while let Ok(incoming) = updates.try_recv() {
        turn.take(incoming, events).await?;
    }
    let (answer, oversized, refused) = (turn.answer, turn.oversized, turn.calls.refused());
    let Some(response) = response else {
        let reason = format!("the agent did not end its turn within {} s of being cancelled", CANCEL_GRACE.as_secs());
        return Ok(match (progress.widened.is_some() || progress.may_write, oversized) {
            (true, _) => progress.failed(reason),
            (false, true) => DriverOutcome::Failed { reason: format!("the answer exceeds 1 MiB; {reason}") },
            // A plan attempt changed nothing, so its stop stands.
            (false, false) => DriverOutcome::Cancelled,
        });
    };
    let response = response.context("the agent's turn failed")?;
    if progress.widened.is_some() {
        return Ok(progress.failed(format!("its turn ended as {:?}", response.stop_reason)));
    }
    if oversized {
        return Ok(DriverOutcome::Failed { reason: "the answer exceeds 1 MiB".into() });
    }
    Ok(match response.stop_reason {
        v1::StopReason::EndTurn if answer.trim().is_empty() && refused => {
            DriverOutcome::Failed { reason: "the agent ended its turn without an answer after one of its requests was refused".into() }
        }
        v1::StopReason::EndTurn if answer.trim().is_empty() => DriverOutcome::Failed { reason: "the agent ended its turn without an answer".into() },
        v1::StopReason::EndTurn => DriverOutcome::Answered { text: answer, binding: (attempt.bind)(&session.0) },
        v1::StopReason::Cancelled => DriverOutcome::Cancelled,
        v1::StopReason::MaxTokens => DriverOutcome::Failed { reason: "the agent ran out of tokens".into() },
        v1::StopReason::MaxTurnRequests => DriverOutcome::Failed { reason: "the agent reached its limit of model requests".into() },
        v1::StopReason::Refusal => DriverOutcome::Failed { reason: "the agent refused the request".into() },
        other => DriverOutcome::Failed { reason: format!("the agent stopped for a reason MiuMiu does not know: {other:?}") },
    })
}

/// The session the attempt runs in, the agent's session mode it is held to
/// and how, and the mode its requests are judged at.
struct HeldSession<'a> {
    id: v1::SessionId,
    /// The agent's session mode the session was set to.
    target: String,
    modes: &'a AcpModes,
    hold: Hold,
    /// The attempt's mode, or approval-required when the agent did not
    /// offer the session mode it maps to and the session fell back.
    judged: EffectiveMode,
}

/// Where the agent reports the session's mode: as its current session mode,
/// or as the value of its select option of this id.
enum Hold {
    Modes,
    Option(v1::SessionConfigId),
}

impl<'a> HeldSession<'a> {
    /// Sets the session `id` to the session mode the entry maps the
    /// attempt's mode to, through its modes or else its mode option, and
    /// confirms it took. Outside plan, an agent that does not offer that
    /// mode falls back to the approval-required row (§3.5), and its requests
    /// are judged at approval-required; one that offers neither, or keeps
    /// another, runs nothing. None once the host asks the attempt to stop.
    async fn hold(
        cx: &acp::v1::ConnectionTo<Agent>,
        stop: &CancellationToken,
        id: v1::SessionId,
        attempt: &'a Attempt<'a>,
        modes: Option<v1::SessionModeState>,
        options: &[v1::SessionConfigOption],
    ) -> Result<Option<Self>> {
        let row = ModeRow::of(&attempt.mode);
        let wanted = super::session_mode(attempt.modes, row).context("the entry maps no session mode to the attempt's mode")?;
        // Plan never falls back: the agent's own plan mode is what keeps a
        // plan attempt from changing anything the agent does not ask about.
        let fallback = super::session_mode(attempt.modes, ModeRow::Runtime(RuntimeMode::ApprovalRequired)).filter(|_| row != ModeRow::Plan);
        let option = match &modes {
            Some(_) => None,
            None => Some(option_of(options, v1::SessionConfigOptionCategory::Mode, "mode").context("the agent offers no session modes, so it cannot be held to one")?),
        };
        let offers = |mode: &str| match (&modes, option) {
            (Some(modes), _) => modes.available_modes.iter().any(|offered| &*offered.id.0 == mode),
            (None, Some(option)) => matches!(&option.kind, v1::SessionConfigKind::Select(select) if values(select).any(|offered| offered == mode)),
            (None, None) => false,
        };
        let (target, judged) = match (offers(wanted), fallback.filter(|mode| offers(mode))) {
            (true, _) => (wanted, attempt.mode),
            (false, Some(fallback)) => {
                tracing::info!(wanted, fallback, "the agent offers no session mode for the attempt's mode; its approval-required mode takes its place");
                (fallback, EffectiveMode { runtime: RuntimeMode::ApprovalRequired, fallback: true, ..attempt.mode })
            }
            (false, None) => bail!("the agent offers no session mode `{wanted}`"),
        };
        let hold = match (&modes, option) {
            (Some(modes), _) => {
                if &*modes.current_mode_id.0 != target {
                    let set = v1::SetSessionModeRequest::new(id.clone(), target.to_owned());
                    or_stopped!(setup(stop, "session/set_mode", cx.send_request(set).block_task()).await);
                }
                Hold::Modes
            }
            (None, Some(option)) => {
                or_stopped!(select(cx, stop, &id, option, target).await);
                Hold::Option(option.id.clone())
            }
            (None, None) => unreachable!("an agent without session modes has a mode option"),
        };
        Ok(Some(Self { id, target: target.to_owned(), modes: attempt.modes, hold, judged }))
    }

    fn ours(&self, update: &v1::SessionNotification) -> bool {
        update.session_id == self.id
    }

    /// How `update` reports the agent widened its mode, if it does: a mode
    /// update naming a session mode the entry maps from no row at or below
    /// the one requests are judged at, or, when the session is held through
    /// a mode option, an update of the options in which that option is gone
    /// or so set. Agents send the options whenever any of them changes, so
    /// one still set as it was reports nothing; a mode no wider (plan, say)
    /// is no widening.
    fn widened(&self, update: &v1::SessionUpdate) -> Option<String> {
        let reported = match (update, &self.hold) {
            (v1::SessionUpdate::CurrentModeUpdate(mode), _) => &*mode.current_mode_id.0,
            (v1::SessionUpdate::ConfigOptionUpdate(options), Hold::Option(id)) => {
                let Some(mode) = options.config_options.iter().find(|option| option.id == *id).and_then(current) else {
                    return Some(format!("the agent left its mode `{}` by no longer reporting its option `{id}`", self.target));
                };
                mode
            }
            _ => return None,
        };
        if reported == self.target || super::narrowest_row(self.modes, reported).is_some_and(|row| row <= ModeRow::of(&self.judged)) {
            return None;
        }
        Some(format!("the agent left its mode `{}` for the wider mode `{reported}`", self.target))
    }

    /// Sets the session's model option to `model`, and confirms it took.
    async fn select_model(&self, cx: &acp::v1::ConnectionTo<Agent>, stop: &CancellationToken, model: &str, options: &[v1::SessionConfigOption]) -> Result<Option<()>> {
        let option = option_of(options, v1::SessionConfigOptionCategory::Model, "model").context("the agent offers no model option")?;
        select(cx, stop, &self.id, option, model).await
    }

    /// Takes in what the agent sent while the session was being set up: it
    /// must not report widening its mode; a permission it asked for is
    /// cancelled, and the rest is dropped. A report sent before the agent
    /// answered the request that set the mode counts too: the client cannot
    /// tell it from a change made after.
    fn take_pending(&self, updates: &mut mpsc::UnboundedReceiver<Incoming>) -> Result<()> {
        while let Ok(incoming) = updates.try_recv() {
            let update = match incoming {
                Incoming::Update(update) => update,
                Incoming::Permission(request, responder) => {
                    calls::answer(responder, &request.options, Verdict::Cancel);
                    continue;
                }
            };
            if !self.ours(&update) {
                continue;
            }
            if let Some(widened) = self.widened(&update.update) {
                bail!("{widened} before the prompt");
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
    held: &'a HeldSession<'a>,
    answer: String,
    oversized: bool,
    /// How the agent first reported widening its mode.
    widened: &'a mut Option<String>,
    /// The turn's tool calls and the requests the agent makes about them.
    calls: Calls<'a>,
    /// The context size the agent last reported.
    context: Option<(u64, u64)>,
}

impl Turn<'_> {
    /// Takes in what the agent sent: adds its text to the answer and to the
    /// turn's preview, records its tool calls and its context size, answers
    /// its requests for permission, and reports the agent widening its mode.
    async fn take(&mut self, incoming: Incoming, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        let update = match incoming {
            Incoming::Update(update) => update,
            Incoming::Permission(request, responder) => return self.calls.request(request, responder, events).await,
        };
        if !self.held.ours(&update) {
            return Ok(());
        }
        if let Some(widened) = self.held.widened(&update.update) {
            if self.widened.is_none() {
                events.send(DriverEvent::Widened { reason: widened.clone() }).await.context("the host stopped listening")?;
                *self.widened = Some(widened);
            }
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
            v1::SessionUpdate::ToolCall(call) => self.calls.call(call, events).await?,
            v1::SessionUpdate::ToolCallUpdate(update) => self.calls.update(update, events).await?,
            v1::SessionUpdate::UsageUpdate(usage) if self.context != Some((usage.used, usage.size)) => {
                self.context = Some((usage.used, usage.size));
                events.send(DriverEvent::ContextUsage { used: usage.used, size: usage.size }).await.context("the host stopped listening")?;
            }
            other => tracing::trace!(update = ?std::mem::discriminant(&other), "ACP update not taken in"),
        }
        Ok(())
    }
}
