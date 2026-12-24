//! One attempt over one connection to `codex app-server` (design §6.4):
//! `initialize` as a stable client, a new or a resumed thread in the
//! attempt's workspace (in plan, with every MCP server off and checked to
//! be), then one turn carrying the permissions of the attempt's mode, read
//! until Codex completes it. After a restart a new connection reads the
//! turn back from its thread instead (`observe`). Both are written against
//! any `Wire`, so Codex's process and the fake app-server of the tests are
//! their two adapters.
use super::{
    gate,
    protocol::{
        Call, ConfigRead, Incoming, Initialize, ItemsView, McpServerState, McpServerStatusList, Notification, RequestId, RpcError, ThreadConfig,
        ThreadItem, ThreadResume, ThreadStart, ThreadTurnsList, Turn as CodexTurn, TurnInterrupt, TurnStart, TurnStatus, UserInput,
    },
    requests::{self, Ours, Requests},
    thread_sandbox, turn_policy, Verdict as Gate,
    wire::Wire,
};
use crate::harness::{
    driver::{DriverEvent, DriverOutcome},
    permission::{Jail, ModeRow, Reach},
};
use anyhow::{bail, Context, Result};
use miumiu_contracts::{harness::NativeBinding, permission::EffectiveMode};
use std::{
    collections::{BTreeSet, VecDeque},
    path::Path,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep_until, Instant},
};
use tokio_util::sync::CancellationToken;

/// How long Codex has to answer each request before the turn runs.
const SETUP_LIMIT: Duration = Duration::from_secs(30);
/// How long an interrupted turn has to end before the connection is dropped.
const INTERRUPT_GRACE: Duration = Duration::from_secs(10);
/// The longest answer kept, as for every external answer.
const ANSWER_LIMIT: usize = 1024 * 1024;
/// The most messages kept while `turn/start` is not answered yet.
const QUEUED_LIMIT: usize = 1024;
/// How many turns a page of `thread/turns/list` holds while looking for
/// the attempt's, newest first, and how many pages are looked through.
const PAGE: u32 = 8;
const PAGES: usize = 16;
/// How many pages of a plan thread's MCP servers are looked through.
const MCP_PAGES: usize = 16;

/// What one attempt asks of Codex.
pub(super) struct Attempt<'a> {
    /// The host's id of the attempt: the turn's `clientUserMessageId`,
    /// which finds it again, and what a request that covers only itself is
    /// about.
    pub attempt_id: &'a str,
    /// The workspace the thread and its turn run in: canonical, outside
    /// every protected path.
    pub cwd: &'a Path,
    /// The mode the attempt runs at.
    pub mode: EffectiveMode,
    /// What the call's features let Codex do beyond reading.
    pub reach: Reach,
    /// Where an edit runs without asking at auto-accept-edits, and what no
    /// request may touch.
    pub jail: Jail<'a>,
    /// The thread to continue, if the attempt continues one.
    pub resume: Option<&'a str>,
    /// The disclosed package, sent as the turn's one text input.
    pub prompt: &'a str,
    /// The native turn the attempt runs as, in the thread it runs in.
    pub bind: &'a (dyn Fn(&str) -> NativeBinding + Send + Sync),
}

/// How the attempt ended, and what Codex's answer to `initialize` showed of
/// its version, if it answered.
pub(super) struct Ended {
    pub verdict: Option<Gate>,
    pub outcome: DriverOutcome,
}

/// How far the attempt got, which decides what a failure means: before the
/// turn was started Codex did nothing; after it, in plan, it changed
/// nothing; at any other mode it may have.
struct Progress {
    verdict: Option<Gate>,
    started: bool,
    may_write: bool,
}

impl Progress {
    fn failed(&self, reason: String) -> DriverOutcome {
        match (self.started, self.may_write) {
            (false, _) => DriverOutcome::NotStarted { reason },
            (true, true) => DriverOutcome::NeedsReconciliation { reason: format!("Codex may have changed things: {reason}") },
            (true, false) => DriverOutcome::Failed { reason },
        }
    }
}

/// Runs `attempt` over `wire`. Every request still held when it returns is
/// cancelled; the caller then closes the connection.
pub(super) async fn run(mut wire: Wire, attempt: &Attempt<'_>, stop: &CancellationToken, events: &mpsc::Sender<DriverEvent>) -> Ended {
    let mut progress = Progress { verdict: None, started: false, may_write: ModeRow::of(&attempt.mode) != ModeRow::Plan };
    let mut requests = Requests::new(attempt);
    let outcome = match converse(&mut wire, &mut requests, attempt, stop, events, &mut progress).await {
        Ok(outcome) => outcome,
        Err(error) => progress.failed(format!("{error:#}")),
    };
    if let Err(error) = requests.cancel(&mut wire).await {
        tracing::debug!(%error, "Codex's last requests could not be cancelled");
    }
    Ended { verdict: progress.verdict, outcome }
}

/// What a step before the turn got: Codex's answer, or none once the host
/// asked the attempt to stop.
type Setup<T> = Option<std::result::Result<T, RpcError>>;

/// Sends `call` and awaits its response for at most `SETUP_LIMIT`, refusing
/// every request Codex makes meanwhile and dropping its notifications: no
/// turn of the attempt runs yet.
async fn setup<C: Call>(wire: &mut Wire, stop: &CancellationToken, call: &C) -> Result<Setup<C::Response>> {
    let id = wire.request(call).await?;
    let answered = async {
        loop {
            match wire.next().await? {
                Incoming::Response { id: answered, result } if answered == id => return anyhow::Ok(result),
                Incoming::Request { id, request } => requests::refuse(wire, id, request).await?,
                Incoming::Response { .. } | Incoming::Notification(_) => {}
            }
        }
    };
    let result = tokio::select! {
        biased;
        _ = stop.cancelled() => return Ok(None),
        answered = tokio::time::timeout(SETUP_LIMIT, answered) => {
            answered.with_context(|| format!("Codex did not answer {} within {} s", C::METHOD, SETUP_LIMIT.as_secs()))??
        }
    };
    Ok(Some(match result {
        Ok(value) => Ok(super::protocol::response::<C>(value)?),
        Err(refused) => Err(refused),
    }))
}

/// The answer of a step before the turn, or out of the function with
/// `Cancelled` once the host asks the attempt to stop.
macro_rules! or_stopped {
    ($setup:expr) => {
        match $setup? {
            Some(answered) => answered,
            None => return Ok(DriverOutcome::Cancelled),
        }
    };
}

/// Shakes hands as a stable client: what Codex's answer shows of its
/// version (`gate`); none once the host asks the attempt to stop. The
/// handshake ends only with a Codex the driver speaks to.
async fn introduce(wire: &mut Wire, stop: &CancellationToken) -> Result<Option<Gate>> {
    let Some(answered) = setup(wire, stop, &Initialize::stable()).await? else { return Ok(None) };
    let introduced = answered.map_err(|refused| anyhow::anyhow!("Codex refused initialize: {}", refused.message))?;
    let verdict = gate(&introduced);
    if verdict.is_ok() {
        wire.initialized().await?;
    }
    Ok(Some(verdict))
}

/// What a Codex started for nothing else shows of its version.
pub(super) async fn introduce_alone(mut wire: Wire) -> Result<Gate> {
    introduce(&mut wire, &CancellationToken::new()).await?.context("nobody stops a probe")
}

/// How the attempt fails on a request Codex refused: a refusal as
/// experimental marks this Codex incompatible.
fn refused(what: &str, refused: RpcError, progress: &mut Progress) -> DriverOutcome {
    if refused.requires_experimental_api() {
        let reason = format!("Codex refused {what} from a stable client as experimental: {}", refused.message);
        progress.verdict = Some(Err(reason.clone()));
        return DriverOutcome::NotStarted { reason };
    }
    progress.failed(format!("Codex refused {what}: {}", refused.message))
}

async fn converse(
    wire: &mut Wire,
    requests: &mut Requests<'_>,
    attempt: &Attempt<'_>,
    stop: &CancellationToken,
    events: &mpsc::Sender<DriverEvent>,
    progress: &mut Progress,
) -> Result<DriverOutcome> {
    let verdict = or_stopped!(introduce(wire, stop).await);
    progress.verdict = Some(verdict.clone());
    if let Err(reason) = verdict {
        return Ok(DriverOutcome::NotStarted { reason });
    }
    let config = match or_stopped!(thread_config(wire, stop, attempt).await) {
        Ok(config) => config,
        Err(error) => return Ok(refused("config/read", error, progress)),
    };
    let thread = match or_stopped!(open(wire, stop, attempt, config.as_ref()).await) {
        Ok(thread) => thread,
        Err(error) => return Ok(refused("thread/start", error, progress)),
    };
    if let Some(config) = &config {
        match or_stopped!(mcp_left_on(wire, stop, &thread, config).await) {
            Ok(None) => {}
            Ok(Some(reason)) => return Ok(DriverOutcome::NotStarted { reason }),
            Err(error) => return Ok(refused("mcpServerStatus/list", error, progress)),
        }
    }
    // Bound before the turn starts: a turn whose receipt is lost is found
    // again in this thread by the attempt's id (`observe`).
    events.send(DriverEvent::Accepted { binding: (attempt.bind)(&thread) }).await.context("the host stopped listening")?;
    let start = TurnStart {
        thread_id: thread.clone(),
        input: vec![UserInput::Text { text: attempt.prompt.to_owned() }],
        cwd: attempt.cwd.to_owned(),
        policy: turn_policy(&attempt.mode, attempt.cwd),
        client_user_message_id: attempt.attempt_id.to_owned(),
    };
    let start_id = wire.request(&start).await?;
    progress.started = true;
    let mut queued = VecDeque::new();
    let turn = match receipt(wire, &start_id, &mut queued).await? {
        Ok(turn) => turn,
        Err(error) => {
            progress.started = false;
            return Ok(refused("turn/start", error, progress));
        }
    };
    let ours = Ours { thread: &thread, turn: &turn };
    let mut reading = Reading { ours, answer: None, oversized: false, failure: None, usage: None, interrupting: false };
    reading.read(wire, requests, queued, attempt, stop, events, progress).await
}

/// What the attempt's thread overrides of the owner's Codex config: in
/// plan, every MCP server off, the owner's by the names Codex reads for the
/// workspace (design §6.10), so that no tool Codex calls without asking
/// changes anything in a plan attempt; none at any other mode, which keeps
/// the owner's servers (O3). Codex's refusal to read its config.
async fn thread_config(wire: &mut Wire, stop: &CancellationToken, attempt: &Attempt<'_>) -> Result<Setup<Option<ThreadConfig>>> {
    if ModeRow::of(&attempt.mode) != ModeRow::Plan {
        return Ok(Some(Ok(None)));
    }
    let read = setup(wire, stop, &ConfigRead::at(attempt.cwd.to_owned())).await?;
    Ok(read.map(|answered| answered.map(|owner| Some(ThreadConfig::without_mcp(owner.config.mcp_servers())))))
}

/// Opens the attempt's thread with `config`: the one it continues, or else
/// a new one in its workspace. A thread Codex no longer has (the owner
/// deleted it) gives way to a new one: the disclosed package carries the
/// history. Its id, or Codex's refusal to start a thread.
async fn open(wire: &mut Wire, stop: &CancellationToken, attempt: &Attempt<'_>, config: Option<&ThreadConfig>) -> Result<Setup<String>> {
    let policy = turn_policy(&attempt.mode, attempt.cwd);
    let sandbox = thread_sandbox(&policy.sandbox_policy);
    if let Some(thread) = attempt.resume {
        let resume = ThreadResume::new(thread.to_owned(), attempt.cwd.to_owned(), policy.approval_policy, policy.approvals_reviewer, sandbox, config.cloned());
        match setup(wire, stop, &resume).await? {
            None => return Ok(None),
            Some(Ok(resumed)) if resumed.thread.id == thread => return Ok(Some(Ok(resumed.thread.id))),
            Some(Ok(resumed)) => bail!("Codex resumed the thread {} for {thread}", resumed.thread.id),
            Some(Err(refused)) => tracing::info!(thread, "Codex refused thread/resume ({}); a new thread takes its place", refused.message),
        }
    }
    let start = ThreadStart {
        cwd: attempt.cwd.to_owned(),
        approval_policy: policy.approval_policy,
        approvals_reviewer: policy.approvals_reviewer,
        sandbox,
        config: config.cloned(),
    };
    Ok(setup(wire, stop, &start).await?.map(|answered| answered.map(|started| started.thread.id)))
}

/// Why the plan thread `thread`, opened with `config`, may still have an
/// MCP server on, as Codex lists the thread's servers; none when every one
/// is off. A server whose state Codex does not give, or gives as anything
/// but `disabled` (`notStarted` included: Codex starts servers lazily), is
/// on, so a server the override did not reach stops the attempt before its
/// turn. So does a server `config` switched off that the list leaves out:
/// an empty or partial list shows nothing of it. Codex's refusal to list
/// them.
async fn mcp_left_on(wire: &mut Wire, stop: &CancellationToken, thread: &str, config: &ThreadConfig) -> Result<Setup<Option<String>>> {
    let mut unlisted: BTreeSet<&str> = config.servers_off().collect();
    let mut cursor = None;
    for _ in 0..MCP_PAGES {
        let page = match setup(wire, stop, &McpServerStatusList::of(thread.to_owned(), cursor)).await? {
            None => return Ok(None),
            Some(Err(refused)) => return Ok(Some(Err(refused))),
            Some(Ok(page)) => page,
        };
        if let Some(on) = page.data.iter().find(|server| server.runtime_status != Some(McpServerState::Disabled)) {
            let state = on.runtime_status.map_or_else(|| "with no state".to_owned(), |state| format!("{state:?}"));
            return Ok(Some(Ok(Some(format!("Codex kept the MCP server `{}` on ({state}) in a plan thread", on.name)))));
        }
        for server in &page.data {
            unlisted.remove(server.name.as_str());
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(Some(Ok(unlisted.first().map(|name| format!("Codex did not list the MCP server `{name}` as off in a plan thread"))))),
        }
    }
    Ok(Some(Ok(Some(format!("Codex listed more than {MCP_PAGES} pages of MCP servers for a plan thread")))))
}

/// Awaits the answer to `turn/start`: the turn's id, or Codex's refusal.
/// What Codex sends before it is kept in `queued`, in order, for the turn.
/// The host's stop waits for it too: the turn can only be interrupted by
/// its id.
async fn receipt(wire: &mut Wire, start: &RequestId, queued: &mut VecDeque<Incoming>) -> Result<std::result::Result<String, RpcError>> {
    let answered = async {
        loop {
            match wire.next().await? {
                Incoming::Response { id, result } if id == *start => return anyhow::Ok(result),
                incoming => {
                    anyhow::ensure!(queued.len() < QUEUED_LIMIT, "Codex sent too much before it answered turn/start");
                    queued.push_back(incoming);
                }
            }
        }
    };
    let result = tokio::time::timeout(SETUP_LIMIT, answered)
        .await
        .with_context(|| format!("Codex did not answer turn/start within {} s", SETUP_LIMIT.as_secs()))??;
    Ok(match result {
        Ok(value) => Ok(super::protocol::response::<TurnStart>(value)?.turn.id),
        Err(refused) => Err(refused),
    })
}

/// The turn as Codex streams it.
struct Reading<'a> {
    ours: Ours<'a>,
    /// The text of the last agent message that is the answer.
    answer: Option<String>,
    oversized: bool,
    /// The error Codex gave up on.
    failure: Option<String>,
    /// The tokens of the turn's model calls so far.
    usage: Option<(u64, u64)>,
    /// Whether the client interrupted the turn, itself or by a cancelled
    /// request.
    interrupting: bool,
}

impl Reading<'_> {
    /// Reads the turn until Codex completes it, answering what it asks.
    /// Once the host asks the attempt to stop, or the owner cancels a
    /// request, every request held is cancelled and the turn interrupted;
    /// Codex then has `INTERRUPT_GRACE` to end it.
    #[allow(clippy::too_many_arguments)]
    async fn read(
        &mut self,
        wire: &mut Wire,
        requests: &mut Requests<'_>,
        mut queued: VecDeque<Incoming>,
        attempt: &Attempt<'_>,
        stop: &CancellationToken,
        events: &mpsc::Sender<DriverEvent>,
        progress: &Progress,
    ) -> Result<DriverOutcome> {
        let mut deadline: Option<Instant> = None;
        loop {
            if (stop.is_cancelled() || requests.cancels_turn()) && deadline.is_none() {
                requests.cancel(wire).await?;
                wire.request(&TurnInterrupt { thread_id: self.ours.thread.to_owned(), turn_id: self.ours.turn.to_owned() }).await?;
                self.interrupting = true;
                deadline = Some(Instant::now() + INTERRUPT_GRACE);
            }
            let incoming = match queued.pop_front() {
                Some(incoming) => incoming,
                None => tokio::select! {
                    incoming = wire.next() => incoming?,
                    (key, verdict) = requests.verdict() => {
                        requests.decide(wire, &key, verdict).await?;
                        continue;
                    }
                    _ = stop.cancelled(), if deadline.is_none() => continue,
                    _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                        let reason = format!("Codex did not end its turn within {} s of the interrupt", INTERRUPT_GRACE.as_secs());
                        return Ok(if progress.may_write { progress.failed(reason) } else { DriverOutcome::Cancelled });
                    }
                },
            };
            match incoming {
                Incoming::Request { id, request } => requests.take(wire, id, request, Some(self.ours), events).await?,
                Incoming::Response { id, result: Err(refused) } => tracing::debug!(?id, message = refused.message, "Codex refused a request of the turn"),
                Incoming::Response { .. } => {}
                Incoming::Notification(notification) => {
                    if let Some(completed) = self.take(notification, requests, events).await? {
                        return self.end(completed, attempt, progress);
                    }
                }
            }
        }
    }

    /// Takes in one notification of the turn: its text, its file changes,
    /// its tokens and its errors; the turn itself once completed.
    async fn take(&mut self, notification: Notification, requests: &mut Requests<'_>, events: &mpsc::Sender<DriverEvent>) -> Result<Option<CodexTurn>> {
        let Ours { thread, turn } = self.ours;
        let ours = |of_thread: &str, of_turn: &str| of_thread == thread && of_turn == turn;
        match notification {
            Notification::AgentMessageDelta(delta) if ours(&delta.thread_id, &delta.turn_id) => {
                events.send(DriverEvent::Draft { text: delta.delta }).await.context("the host stopped listening")?;
            }
            Notification::ItemStarted(started) if ours(&started.thread_id, &started.turn_id) => {
                if let ThreadItem::FileChange { id, changes } = started.item {
                    requests.changes(id, changes);
                }
            }
            Notification::ItemCompleted(completed) if ours(&completed.thread_id, &completed.turn_id) => {
                if let Some(text) = final_text(&completed.item) {
                    self.oversized = text.len() > ANSWER_LIMIT;
                    self.answer = Some(text.to_owned());
                }
            }
            // `last` counts one model call; their sum is the turn's tokens.
            Notification::TokenUsage(updated) if ours(&updated.thread_id, &updated.turn_id) => {
                let last = updated.token_usage.last;
                tracing::debug!(thread, turn, ?last, total = ?updated.token_usage.total, "Codex token usage");
                let (input, output) = self.usage.unwrap_or_default();
                let summed = (input.saturating_add(last.input_tokens), output.saturating_add(last.output_tokens));
                self.usage = Some(summed);
                let usage = DriverEvent::Usage { input_tokens: summed.0, output_tokens: summed.1 };
                events.send(usage).await.context("the host stopped listening")?;
            }
            Notification::Error(error) if ours(&error.thread_id, &error.turn_id) => {
                match error.will_retry {
                    true => tracing::debug!(message = error.error.message, "Codex retries its turn"),
                    false => self.failure = Some(error.error.message),
                }
            }
            Notification::TurnCompleted(completed) if completed.thread_id == thread && completed.turn.id == turn => return Ok(Some(completed.turn)),
            Notification::Malformed { method, reason } => tracing::debug!(method, reason, "Codex sent a notification MiuMiu cannot read"),
            Notification::Other { method } => tracing::trace!(method, "Codex notification not taken in"),
            _ => {}
        }
        Ok(None)
    }

    /// How the attempt ends with Codex's completed `turn`.
    fn end(&self, turn: CodexTurn, attempt: &Attempt<'_>, progress: &Progress) -> Result<DriverOutcome> {
        Ok(match turn.status {
            TurnStatus::Completed => {
                let listed = (turn.items_view == ItemsView::Full).then(|| turn.items.iter().rev().find_map(final_text)).flatten();
                match listed.map(str::to_owned).or_else(|| self.answer.clone()) {
                    Some(text) if text.len() > ANSWER_LIMIT || self.oversized => DriverOutcome::Failed { reason: "the answer exceeds 1 MiB".into() },
                    Some(text) if !text.trim().is_empty() => DriverOutcome::Answered { text, binding: (attempt.bind)(self.ours.thread) },
                    _ => DriverOutcome::Failed { reason: "Codex completed its turn without an answer".into() },
                }
            }
            TurnStatus::Failed => {
                let reason = turn.error.map(|error| error.message).or_else(|| self.failure.clone());
                DriverOutcome::Failed { reason: reason.unwrap_or_else(|| "Codex reported a failed turn".into()) }
            }
            TurnStatus::Interrupted if self.interrupting => DriverOutcome::Cancelled,
            TurnStatus::Interrupted => progress.failed("Codex interrupted the turn".into()),
            TurnStatus::InProgress | TurnStatus::Unknown => progress.failed(format!("Codex completed its turn as {:?}", turn.status)),
        })
    }
}

/// The text of an agent message that is the answer: its final answer, or a
/// message the model did not mark.
fn final_text(item: &ThreadItem) -> Option<&str> {
    use super::protocol::MessagePhase;
    match item {
        ThreadItem::AgentMessage { text, phase: None | Some(MessagePhase::FinalAnswer), .. } => Some(text),
        _ => None,
    }
}

/// After a restart, reads back what became of the turn `binding` names,
/// over `wire`: the turn in its thread whose opening message carries the
/// attempt's id (`clientUserMessageId`, which the binding keeps as its turn),
/// found whether or not `turn/start` was answered. A completed turn answers
/// from its full items, a failed one fails, one cut short (interrupted, or
/// in progress with no process left behind it) awaits reconciliation; none
/// when the turn is not found or Codex does not say how it ended. Also what
/// `initialize` showed of Codex's version.
pub(super) async fn observe(mut wire: Wire, binding: &NativeBinding) -> (Option<Gate>, Result<Option<DriverOutcome>>) {
    let stop = CancellationToken::new();
    let mut progress = Progress { verdict: None, started: false, may_write: false };
    let observed = async {
        let verdict = introduce(&mut wire, &stop).await?.context("nobody stops an observation")?;
        progress.verdict = Some(verdict.clone());
        verdict.map_err(anyhow::Error::msg)?;
        let Some((turn, cursor, at)) = find(&mut wire, &stop, binding).await? else { return Ok(None) };
        let turn = match (turn.status, turn.items_view) {
            (TurnStatus::Completed, view) if view != ItemsView::Full => {
                let full = ThreadTurnsList { thread_id: binding.native_thread_id.clone(), cursor, limit: Some(at + 1), items_view: Some(ItemsView::Full) };
                let page = setup(&mut wire, &stop, &full).await?.context("nobody stops an observation")?.map_err(|r| anyhow::anyhow!(r.message))?;
                page.data.into_iter().find(|listed| listed.id == turn.id).context("the turn left its thread while it was read")?
            }
            _ => turn,
        };
        Ok(match turn.status {
            TurnStatus::Completed => Some(match turn.items.iter().rev().find_map(final_text) {
                Some(text) if !text.trim().is_empty() && text.len() <= ANSWER_LIMIT => DriverOutcome::Answered { text: text.to_owned(), binding: binding.clone() },
                _ => DriverOutcome::Failed { reason: "Codex completed its turn without an answer".into() },
            }),
            TurnStatus::Failed => Some(DriverOutcome::Failed { reason: turn.error.map_or_else(|| "Codex reported a failed turn".into(), |error| error.message) }),
            TurnStatus::Interrupted | TurnStatus::InProgress => Some(DriverOutcome::NeedsReconciliation { reason: format!("Codex's turn was cut short ({:?})", turn.status) }),
            TurnStatus::Unknown => None,
        })
    }
    .await;
    (progress.verdict, observed)
}

/// Looks through the thread's turns, newest first, for the one whose
/// opening message carries the binding's turn: the turn, the cursor of its
/// page and where in the page it is.
async fn find(wire: &mut Wire, stop: &CancellationToken, binding: &NativeBinding) -> Result<Option<(CodexTurn, Option<String>, u32)>> {
    let mut cursor = None;
    for _ in 0..PAGES {
        let list = ThreadTurnsList { thread_id: binding.native_thread_id.clone(), cursor: cursor.clone(), limit: Some(PAGE), items_view: None };
        let page = match setup(wire, stop, &list).await?.context("nobody stops an observation")? {
            Ok(page) => page,
            Err(refused) => bail!("Codex refused to list the thread's turns: {}", refused.message),
        };
        let opened = |turn: &CodexTurn| turn.items.iter().any(|item| matches!(item, ThreadItem::UserMessage { client_id: Some(id), .. } if *id == binding.turn_id));
        if let Some((at, turn)) = page.data.into_iter().enumerate().find(|(_, turn)| opened(turn)) {
            return Ok(Some((turn, cursor, at as u32)));
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(None),
        }
    }
    Ok(None)
}
