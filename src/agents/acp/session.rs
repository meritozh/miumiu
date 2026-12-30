//! An attempt opens one session, holds its options, submits one prompt,
//! then follows its foreground state through Running to a terminal Idle.
use super::{
    calls::Calls,
    client::{self, Connection, Inbound, Inbox},
    spec::{narrowest_row, session_mode},
};
use crate::kernel::ports::{Observed, ExternalEnd};
use acp_core::{
    acp::{self, Client, ConnectTo},
    schema as v2,
};
use anyhow::{bail, ensure, Context, Result};
use miumiu_core::{
    agents::NativeBinding,
    permission::{EffectiveMode, Jail, ModeRow, Reach, RuntimeMode},
    is_option_choice, AgentOption, AgentOptionCategory, AgentOptionChoice, AgentOptionValue,
    MAX_CHOICES, MAX_OPTIONS, MAX_OPTION_TEXT,
};
use plugin_config::AcpModes;
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep_until, Instant},
};
use tokio_util::sync::CancellationToken;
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
    pub modes: Option<&'a AcpModes>,
    pub usage: Option<super::spec::UsageReader>,
    /// The mode the attempt runs at; the entry maps it to a session mode.
    pub mode: EffectiveMode,
    /// What the call's features let the agent do beyond reading.
    pub reach: Reach,
    /// Where an edit runs without asking at auto-accept-edits.
    pub jail: Jail<'a>,
    /// Session choices take precedence over the entry's model.
    pub default_model: Option<&'a str>,
    pub options: &'a BTreeMap<String, AgentOptionValue>,
    /// The session this prompt continues. A delta cannot start a new session.
    pub resume: Option<&'a str>,
    /// The disclosed package, sent as one text block.
    pub prompt: &'a str,
    /// The native turn the attempt runs as, in the session it runs in.
    pub bind: &'a (dyn Fn(&str) -> NativeBinding + Send + Sync),
}

/// How the attempt ended, and the name and version the agent gave if it
/// answered `initialize` in protocol v2 (the SDK refuses any other).
pub(super) struct Ended {
    pub introduced: Option<String>,
    pub outcome: ExternalEnd,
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
    fn failed(&self, reason: String) -> ExternalEnd {
        match (&self.widened, self.prompted) {
            (Some(widened), _) => ExternalEnd::NeedsReconciliation {
                reason: format!("{widened}: {reason}"),
            },
            (None, false) => ExternalEnd::NotStarted { reason },
            (None, true) if self.may_write => ExternalEnd::NeedsReconciliation {
                reason: format!("the agent may have changed things: {reason}"),
            },
            (None, true) => ExternalEnd::Failed { reason },
        }
    }
}

pub(super) async fn run(
    agent: impl ConnectTo<Client>,
    attempt: &Attempt<'_>,
    stop: &CancellationToken,
    events: &mpsc::Sender<Observed>,
) -> Ended {
    let mut progress = Progress::default();
    let state = &mut progress;
    let result = client::connect(agent, |cx, mut inbox| async move {
        let mut held = tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(ExternalEnd::Cancelled),
            opened = open(&cx, &mut inbox, attempt, state) => opened?,
        };
        let binding = (attempt.bind)(&held.id.0);
        let (permit, committed) = tokio::sync::oneshot::channel();
        events.send(Observed::Prepared { binding: binding.clone(), permit })
            .await.context("the host stopped listening")?;
        tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(ExternalEnd::Cancelled),
            result = committed => result.context("submission was not authorized")?,
        }
        held.check_pending(&mut inbox)?;
        inbox.track_usage(attempt.usage, attempt.resume == Some(&held.id.0));
        let prompt = v2::PromptRequest::new(
            held.id.clone(),
            vec![v2::ContentBlock::Text(v2::TextContent::new(attempt.prompt))],
        ).idempotency_key(v2::IdempotencyKey::new(attempt.attempt_id.to_owned())?);
        state.may_write = ModeRow::of(&held.judged) != ModeRow::Plan;
        state.prompted = true;
        let response = match client::timed("session/prompt", cx.send_request(prompt).block_task()).await? {
            Ok(response) => response,
            Err(error) => {
                state.prompted = acp::is_connection_terminated(&error) || acp::is_incoming_transport_closed(&error);
                return Err(error).context("the agent refused session/prompt");
            }
        };
        events
            .send(Observed::Accepted { binding, message_id: response.message_id.0.to_string() })
            .await
            .context("the host stopped listening")?;
        if !held.recorded.is_empty() {
            emit(events, Observed::Options {
                options: std::mem::take(&mut held.recorded),
            }).await?;
        }
        drain(&cx, &mut inbox, &held, attempt, stop, events, state).await
    })
    .await;
    let outcome = match result {
        Ok(outcome) => outcome,
        // A dropped update could have widened even a plan session.
        Err(error) if progress.prompted && error.is::<client::LostUpdate>() =>
            ExternalEnd::NeedsReconciliation { reason: error.to_string() },
        Err(error) if error.is::<ResumeRefused>() => ExternalEnd::ResumeRefused { reason: format!("{error:#}") },
        Err(error) => progress.failed(format!("{error:#}")),
    };
    Ended {
        introduced: progress.introduced,
        outcome,
    }
}

async fn open<'a>(
    cx: &Connection,
    inbox: &mut Inbox,
    attempt: &'a Attempt<'a>,
    progress: &mut Progress,
) -> Result<HeldSession<'a>> {
    progress.introduced = Some(client::initialize(cx, inbox).await?);
    let (id, mut options) = restore(cx, inbox, attempt).await?;
    let mut held = HeldSession {
        id,
        mode: None,
        judged: attempt.mode,
        recorded: Vec::new(),
    };
    if let Some(modes) = attempt.modes {
        let option =
            option_of(&options, v2::SessionConfigOptionCategory::Mode, "mode").context("the agent offers no session modes")?;
        let (target, judged) = choose(modes, attempt.mode, option)?;
        held.mode = Some(Mode {
            id: option.config_id.clone(),
            target,
            modes,
        });
        held.judged = judged;
        if let Some(changed) = set(cx, &held.id, option, &AgentOptionValue::Choice(target.into())).await? {
            options = changed;
        }
        held.check_pending(inbox)?;
    }
    for (id, value) in wanted(attempt, &options)? {
        let Some(option) = options.iter().find(|option| &*option.config_id.0 == id) else {
            bail!("the agent no longer offers its option `{id}`");
        };
        if governs_mode(option) {
            bail!("the agent's option `{id}` is its session mode, which MiuMiu's mode governs");
        }
        let Some(changed) = set(cx, &held.id, option, &value).await? else {
            continue;
        };
        if let Some(reason) = held.widened(&changed) {
            if option.category == Some(v2::SessionConfigOptionCategory::Model) || id == "model" {
                bail!("the agent left its mode while selecting a model");
            }
            bail!("{reason} while setting option `{id}`");
        }
        options = changed;
    }
    held.check_pending(inbox)?;
    held.recorded = record(&options);
    Ok(held)
}

/// Selecting the model may replace the other choices. Resolve each of them
/// against the latest reply, in id order.
fn wanted(
    attempt: &Attempt<'_>,
    options: &[v2::SessionConfigOption],
) -> Result<impl Iterator<Item = (String, AgentOptionValue)>> {
    let mut wanted = attempt.options.clone();
    let model = option_of(options, v2::SessionConfigOptionCategory::Model, "model");
    if let Some(default) = attempt.default_model {
        let option = model.context("the agent offers no model option")?;
        wanted
            .entry(option.config_id.to_string())
            .or_insert_with(|| AgentOptionValue::Choice(default.into()));
    }
    let first = model.and_then(|option| wanted.remove_entry(&*option.config_id.0));
    Ok(first.into_iter().chain(wanted))
}

fn governs_mode(option: &v2::SessionConfigOption) -> bool {
    option.category == Some(v2::SessionConfigOptionCategory::Mode) || &*option.config_id.0 == "mode"
}

#[derive(Debug, thiserror::Error)]
#[error("the agent refused session/resume for a continuation")]
struct ResumeRefused;

async fn restore(
    cx: &Connection,
    inbox: &mut Inbox,
    attempt: &Attempt<'_>,
) -> Result<(v2::SessionId, Vec<v2::SessionConfigOption>)> {
    if let Some(id) = attempt.resume {
        let resume = v2::ResumeSessionRequest::new(id.to_owned(), attempt.cwd);
        let loaded = match client::opening(inbox, "session/resume", cx.send_request(resume).block_task()).await? {
            Ok(loaded) => loaded,
            Err(error) if acp::is_connection_terminated(&error) || acp::is_incoming_transport_closed(&error) => {
                return Err(error).context("lost connection during session/resume");
            }
            Err(error) => return Err(error).context(ResumeRefused),
        };
        return Ok((v2::SessionId::new(id.to_owned()), loaded.config_options));
    }
    let new = v2::NewSessionRequest::new(attempt.cwd);
    let opened = client::opening(inbox, "session/new", cx.send_request(new).block_task())
        .await?
        .context("the agent refused session/new")?;
    Ok((opened.session_id, opened.config_options))
}

struct HeldSession<'a> {
    id: v2::SessionId,
    mode: Option<Mode<'a>>,
    judged: EffectiveMode,
    recorded: Vec<AgentOption>,
}

struct Mode<'a> {
    id: v2::SessionConfigId,
    target: &'a str,
    modes: &'a AcpModes,
}

fn choose<'a>(modes: &'a AcpModes, mode: EffectiveMode, option: &v2::SessionConfigOption) -> Result<(&'a str, EffectiveMode)> {
    let row = ModeRow::of(&mode);
    let wanted = session_mode(modes, row).context("no session mode mapped")?;
    let offers = |id: &str| matches!(&option.kind, v2::SessionConfigKind::Select(select) if offers_value(select, id));
    if offers(wanted) {
        return Ok((wanted, mode));
    }
    let fallback = modes
        .approval_required
        .as_deref()
        .filter(|id| row != ModeRow::Plan && offers(id));
    let Some(target) = fallback else {
        bail!("the agent offers no session mode `{wanted}`");
    };
    Ok((
        target,
        EffectiveMode {
            runtime: RuntimeMode::ApprovalRequired,
            fallback: true,
            ..mode
        },
    ))
}

impl HeldSession<'_> {
    fn widened(&self, options: &[v2::SessionConfigOption]) -> Option<String> {
        let Mode { id, target, modes } = self.mode.as_ref()?;
        let Some(AgentOptionValue::Choice(reported)) =
            options.iter().find(|option| &option.config_id == id).and_then(value_of)
        else {
            return Some(format!(
                "the agent left its mode `{target}` by no longer reporting its option `{id}`"
            ));
        };
        if reported == *target || narrowest_row(modes, &reported).is_some_and(|row| row <= ModeRow::of(&self.judged)) {
            return None;
        }
        Some(format!("the agent left its mode `{target}` for the wider mode `{reported}`"))
    }

    fn check_pending(&self, inbox: &mut Inbox) -> Result<()> {
        while let Some(frame) = inbox.try_recv()? {
            let Some(update) = frame.before_prompt() else { continue };
            if update.session_id != self.id {
                continue;
            }
            let v2::SessionUpdate::ConfigOptionUpdate(options) = update.update else {
                continue;
            };
            if let Some(reason) = self.widened(&options.config_options) {
                bail!("{reason} before the prompt");
            }
        }
        Ok(())
    }
}

async fn set(
    cx: &Connection,
    session: &v2::SessionId,
    option: &v2::SessionConfigOption,
    value: &AgentOptionValue,
) -> Result<Option<Vec<v2::SessionConfigOption>>> {
    let id = &option.config_id;
    let target = match (&option.kind, value) {
        (v2::SessionConfigKind::Select(select), AgentOptionValue::Choice(v)) => {
            ensure!(
                offers_value(select, v),
                "the agent's option `{id}` offers no value `{v}`"
            );
            v2::SessionConfigOptionValue::id(v.clone())
        }
        (v2::SessionConfigKind::Boolean(_), AgentOptionValue::Toggle(v)) => {
            v2::SessionConfigOptionValue::boolean(*v)
        }
        (_, AgentOptionValue::Choice(_)) => {
            bail!("the agent's option `{id}` offers no values to choose from")
        }
        (_, AgentOptionValue::Toggle(_)) => bail!("the agent's option `{id}` is not a toggle"),
    };
    if value_of(option).as_ref() == Some(value) {
        return Ok(None);
    }
    let set = v2::SetSessionConfigOptionRequest::new(session.clone(), id.clone(), target);
    let set = client::timed(
        "session/set_config_option",
        cx.send_request(set).block_task(),
    )
    .await??;
    let now = set
        .config_options
        .iter()
        .find(|option| option.config_id == *id)
        .and_then(value_of);
    if now.as_ref() != Some(value) {
        let display = |value: &AgentOptionValue| match value {
            AgentOptionValue::Choice(v) => v.clone(),
            AgentOptionValue::Toggle(v) => v.to_string(),
        };
        bail!(
            "the agent kept its option `{id}` at {:?}, not `{}`",
            now.as_ref().map(display),
            display(value)
        );
    }
    Ok(Some(set.config_options))
}

fn value_of(option: &v2::SessionConfigOption) -> Option<AgentOptionValue> {
    match &option.kind {
        v2::SessionConfigKind::Select(select) => {
            Some(AgentOptionValue::Choice(select.current_value.to_string()))
        }
        v2::SessionConfigKind::Boolean(toggle) => {
            Some(AgentOptionValue::Toggle(toggle.current_value))
        }
        _ => None,
    }
}

/// The session's option of `category`, or else of id `id`.
fn option_of<'a>(
    options: &'a [v2::SessionConfigOption],
    category: v2::SessionConfigOptionCategory,
    id: &str,
) -> Option<&'a v2::SessionConfigOption> {
    options
        .iter()
        .find(|option| option.category.as_ref() == Some(&category))
        .or_else(|| options.iter().find(|option| &*option.config_id.0 == id))
}

fn offers_value(select: &v2::SessionConfigSelect, value: &str) -> bool {
    choices(select).any(|choice| &*choice.value.0 == value)
}

fn choices(
    select: &v2::SessionConfigSelect,
) -> impl Iterator<Item = &v2::SessionConfigSelectOption> {
    let (flat, groups): (&[_], &[_]) = match &select.options {
        v2::SessionConfigSelectOptions::Ungrouped(options) => (options, &[]),
        v2::SessionConfigSelectOptions::Grouped(groups) => (&[], groups),
        _ => (&[], &[]),
    };
    flat.iter()
        .chain(groups.iter().flat_map(|group| &group.options))
}

fn record(options: &[v2::SessionConfigOption]) -> Vec<AgentOption> {
    options
        .iter()
        .filter_map(record_option)
        .take(MAX_OPTIONS)
        .collect()
}

fn record_option(option: &v2::SessionConfigOption) -> Option<AgentOption> {
    let id = &*option.config_id.0;
    if governs_mode(option) {
        return None;
    }
    let value = value_of(option)?;
    // Never truncate an opaque id into a different selectable value.
    if !is_option_choice(id, Some(&value)) {
        return None;
    }
    let text = |s: &str| s[..s.floor_char_boundary(MAX_OPTION_TEXT)].to_owned();
    let category = match option.category {
        Some(v2::SessionConfigOptionCategory::Model) => AgentOptionCategory::Model,
        Some(v2::SessionConfigOptionCategory::ThoughtLevel) => AgentOptionCategory::ThoughtLevel,
        _ => AgentOptionCategory::Other,
    };
    let choices = match &option.kind {
        v2::SessionConfigKind::Select(select) => choices(select)
            .filter_map(|choice| {
                let value = AgentOptionValue::Choice(choice.value.to_string());
                is_option_choice(id, Some(&value)).then(|| AgentOptionChoice {
                    value: choice.value.to_string(),
                    name: text(&choice.name),
                })
            })
            .take(MAX_CHOICES)
            .collect(),
        _ => Vec::new(),
    };
    Some(AgentOption {
        id: id.into(),
        name: text(&option.name),
        category,
        value,
        choices,
    })
}

#[derive(PartialEq)]
enum Foreground {
    Accepted,
    Running,
    WaitingForPermission,
}

struct Turn<'a> {
    held: &'a HeldSession<'a>,
    calls: Calls<'a>,
    messages: Vec<(v2::MessageId, String)>,
    bytes: usize,
    oversized: bool,
    foreground: Foreground,
    context: (Option<u64>, Option<u64>),
    usage_reader: Option<super::spec::UsageReader>,
    resumed: bool,
}

async fn drain(
    cx: &Connection,
    inbox: &mut Inbox,
    held: &HeldSession<'_>,
    attempt: &Attempt<'_>,
    stop: &CancellationToken,
    events: &mpsc::Sender<Observed>,
    progress: &mut Progress,
) -> Result<ExternalEnd> {
    let mut turn = Turn {
        held,
        calls: Calls::new(attempt, held.judged, &held.id),
        messages: Vec::new(),
        bytes: 0,
        oversized: false,
        foreground: Foreground::Accepted,
        context: (None, None),
        usage_reader: attempt.usage,
        resumed: attempt.resume == Some(&held.id.0),
    };
    let mut deadline = None;
    let reason = 'draining: loop {
        if deadline.is_none()
            && (stop.is_cancelled() || turn.oversized || progress.widened.is_some() || turn.calls.cancels_turn())
        {
            deadline = Some(Instant::now() + CANCEL_GRACE);
            turn.calls.cancel();
            // BackendAgent drops pending responders at session/cancel. Its
            // Running notification acknowledges the last permission reply.
            let ack = Instant::now() + Duration::from_millis(250);
            while turn.foreground == Foreground::WaitingForPermission {
                let Ok(frame) = tokio::time::timeout_at(ack, inbox.recv()).await else {
                    break;
                };
                if let Some(reason) = turn.take(frame?, events, progress).await? {
                    break 'draining Some(reason);
                }
            }
            cx.send_notification(v2::CancelSessionNotification::new(held.id.clone()))
                .context("cannot cancel the agent's turn")?;
        }
        tokio::select! {
            biased;
            _ = stop.cancelled(), if deadline.is_none() => {}
            _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => break None,
            (id, verdict) = turn.calls.verdict() => turn.calls.answer(&id, verdict),
            incoming = inbox.recv() => {
                if let Some(reason) = turn.take(incoming?, events, progress).await? {
                    break Some(reason);
                }
            }
            _ = cx.incoming_closed() => {
                while let Some(frame) = inbox.try_recv()? {
                    if let Some(reason) = turn.take(frame, events, progress).await? {
                        break 'draining Some(reason);
                    }
                }
                bail!("the agent disconnected during its turn");
            }
        }
    };
    turn.calls.cancel();
    let Some(reason) = reason else {
        let reason = format!(
            "the agent did not end its turn within {} s of being cancelled",
            CANCEL_GRACE.as_secs()
        );
        return Ok(match (progress.widened.is_some() || progress.may_write, turn.oversized) {
            (true, _) => progress.failed(reason),
            (false, true) => ExternalEnd::Failed {
                reason: format!("the answer exceeds 1 MiB; {reason}"),
            },
            (false, false) => ExternalEnd::Cancelled,
        });
    };
    if progress.widened.is_some() {
        return Ok(progress.failed(format!("its turn ended as {reason:?}")));
    }
    if turn.oversized {
        return Ok(ExternalEnd::Failed {
            reason: "the answer exceeds 1 MiB".into(),
        });
    }
    let answer: String = turn.messages.into_iter().map(|(_, text)| text).collect();
    let refused = turn.calls.refused();
    Ok(match reason {
        v2::StopReason::Error(error) => progress.failed(format!("the agent's turn failed: {:?}", error.error)),
        v2::StopReason::EndTurn if answer.trim().is_empty() && refused => ExternalEnd::Failed {
            reason: "the agent ended its turn without an answer after one of its requests was refused".into(),
        },
        v2::StopReason::EndTurn if answer.trim().is_empty() => ExternalEnd::Failed {
            reason: "the agent ended its turn without an answer".into(),
        },
        v2::StopReason::EndTurn => ExternalEnd::Answered {
            text: answer,
            binding: (attempt.bind)(&held.id.0),
        },
        v2::StopReason::Cancelled => ExternalEnd::Cancelled,
        v2::StopReason::MaxTokens => ExternalEnd::Failed {
            reason: "the agent ran out of tokens".into(),
        },
        v2::StopReason::MaxTurnRequests => ExternalEnd::Failed {
            reason: "the agent reached its limit of model requests".into(),
        },
        v2::StopReason::Refusal => ExternalEnd::Failed {
            reason: "the agent refused the request".into(),
        },
        other => progress.failed(format!("the agent stopped for a reason MiuMiu does not know: {other:?}")),
    })
}

async fn emit(events: &mpsc::Sender<Observed>, event: Observed) -> Result<()> {
    events.send(event).await.context("attempt event sink closed")
}

impl Turn<'_> {
    async fn take(
        &mut self,
        frame: Inbound,
        events: &mpsc::Sender<Observed>,
        progress: &mut Progress,
    ) -> Result<Option<v2::StopReason>> {
        let update = match frame {
            Inbound::Permission(request, responder) => {
                self.calls.request(request, responder, events).await?;
                return Ok(None);
            }
            Inbound::Update(update) if update.session_id == self.held.id => update.update,
            _ => return Ok(None),
        };
        use v2::SessionUpdate::*;
        match update {
            StateUpdate(v2::StateUpdate::Running(_)) => self.foreground = Foreground::Running,
            StateUpdate(v2::StateUpdate::RequiresAction(_)) if self.foreground == Foreground::Running => {
                self.foreground = Foreground::WaitingForPermission;
            }
            StateUpdate(v2::StateUpdate::Idle(idle)) if self.foreground != Foreground::Accepted => {
                return Ok(Some(
                    idle.stop_reason.context("the agent ended its turn without a stop reason")?,
                ));
            }
            ConfigOptionUpdate(options) if progress.widened.is_none() => {
                if let Some(reason) = self.held.widened(&options.config_options) {
                    progress.widened = Some(reason.clone());
                    emit(events, Observed::Widened { reason }).await?;
                }
            }
            AgentMessageChunk(chunk) => {
                if let v2::ContentBlock::Text(text) = chunk.content {
                    self.message(chunk.message_id, text.text, false, events).await?;
                }
            }
            AgentMessage(message) if !message.content.is_undefined() => {
                let text = acp_core::flatten_content_blocks(&message.content.take().unwrap_or_default());
                self.message(message.message_id, text, true, events).await?;
            }
            ToolCallUpdate(update) => self.calls.update(update, events).await?,
            UsageUpdate(usage) => self.usage(usage, events).await?,
            _ => {}
        }
        Ok(None)
    }

    async fn message(
        &mut self,
        id: v2::MessageId,
        text: String,
        replace: bool,
        events: &mpsc::Sender<Observed>,
    ) -> Result<()> {
        if self.oversized {
            return Ok(());
        }
        let at = self.messages.iter().position(|(key, _)| *key == id).unwrap_or_else(|| {
            self.messages.push((id, String::new()));
            self.messages.len() - 1
        });
        let current = &mut self.messages[at].1;
        if replace {
            self.bytes -= current.len();
        }
        self.bytes += text.len();
        if self.bytes > ANSWER_LIMIT {
            self.oversized = true;
            return Ok(());
        }
        let draft = if replace {
            let delta = text.strip_prefix(&*current).unwrap_or(&text).to_owned();
            *current = text;
            delta
        } else {
            current.push_str(&text);
            text
        };
        if !draft.is_empty() {
            emit(events, Observed::Draft { text: draft }).await?;
        }
        Ok(())
    }

    async fn usage(&mut self, usage: v2::UsageUpdate, events: &mpsc::Sender<Observed>) -> Result<()> {
        if let Some((input_tokens, output_tokens)) = self.usage_reader.and_then(|read| read(usage.meta.value()?, self.resumed)) {
            emit(
                events,
                Observed::Usage {
                    input_tokens,
                    output_tokens,
                },
            )
            .await?;
        }
        let previous = self.context;
        if !usage.used.is_undefined() {
            self.context.0 = usage.used.take();
        }
        if !usage.size.is_undefined() {
            self.context.1 = usage.size.take();
        }
        if let (Some(used), Some(size)) = self.context {
            if previous != self.context {
                emit(events, Observed::ContextUsage { used, size }).await?;
            }
        }
        Ok(())
    }
}
