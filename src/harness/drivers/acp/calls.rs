//! The tool calls of one native turn and the permissions the agent asks for
//! them. Each report of a tool call is merged by its id, so a request that
//! names only the id is judged by the kind and locations reported before
//! it. A request is answered at once when the attempt's mode decides it
//! (`permission::agent_disposition`), and otherwise put to the owner through
//! the host; its responder is held until the host's verdict comes, and every
//! responder still held when the turn is cancelled or ends is answered
//! `Cancelled`, as the protocol requires. Nothing is ever answered with
//! `AllowAlways`: a standing rule would live in the agent, out of the
//! owner's sight (R20). `Cancelled` means the turn was cancelled, so a
//! request answered so while the turn runs (the owner cancelled it, or the
//! agent offered no option to allow or refuse it once) cancels the turn.
use super::session::Attempt;
use crate::harness::{
    driver::{AskedApproval, DriverEvent, ToolActivity, Verdict},
    permission::{agent_disposition, canonical, Disposition, ModeRow, Operation, OperationKind},
};
use agent_client_protocol::{self as acp, v1::schema as v1};
use anyhow::{Context, Result};
use futures::{future::BoxFuture, stream::FuturesUnordered, FutureExt, StreamExt};
use miumiu_contracts::permission::{EffectiveMode, RequestKind};
use serde_json::{json, Value};
use std::{collections::HashMap, path::PathBuf};
use tokio::sync::mpsc;

/// The longest title or description recorded or shown to the owner.
const SHOWN: usize = 512;
/// The most locations of one tool call that are recorded.
const RECORDED_LOCATIONS: usize = 32;

/// The responder of a permission request the agent waits on.
pub(super) type Responder = acp::v1::Responder<v1::RequestPermissionResponse>;

/// What has been reported of one tool call so far.
#[derive(Default)]
struct Call {
    kind: Option<v1::ToolKind>,
    title: String,
    status: Option<v1::ToolCallStatus>,
    locations: Vec<PathBuf>,
    raw_input: Option<Value>,
}

impl Call {
    fn merge(&mut self, fields: &v1::ToolCallUpdateFields) {
        if let Some(kind) = fields.kind {
            self.kind = Some(kind);
        }
        if let Some(status) = fields.status {
            self.status = Some(status);
        }
        if let Some(title) = &fields.title {
            self.title.clone_from(title);
        }
        if let Some(locations) = &fields.locations {
            self.locations = locations.iter().map(|location| location.path.clone()).collect();
        }
        if let Some(raw_input) = &fields.raw_input {
            self.raw_input = Some(raw_input.clone());
        }
    }

    fn kind(&self) -> v1::ToolKind {
        self.kind.unwrap_or_default()
    }

    /// How the host records the call.
    fn activity(&self, id: &v1::ToolCallId) -> ToolActivity {
        ToolActivity {
            id: shown(&id.0),
            kind: name(self.kind()),
            title: shown(&self.title),
            status: self.status.map(name).unwrap_or_else(|| "pending".into()),
            locations: self.locations.iter().take(RECORDED_LOCATIONS).cloned().collect(),
        }
    }
}

/// A request the owner decides, and how its agent waits.
struct Held {
    responder: Responder,
    options: Vec<v1::PermissionOption>,
}

pub(super) struct Calls<'a> {
    attempt: &'a Attempt<'a>,
    /// The mode requests are judged at: the attempt's, or approval-required
    /// when the agent did not offer the session mode it maps to.
    judged: EffectiveMode,
    session: &'a v1::SessionId,
    merged: HashMap<v1::ToolCallId, Call>,
    /// What was last recorded of each call.
    recorded: HashMap<v1::ToolCallId, ToolActivity>,
    held: HashMap<String, Held>,
    verdicts: FuturesUnordered<BoxFuture<'static, (String, Verdict)>>,
    /// How many requests were put to the owner, which numbers the next.
    asked: u64,
    /// Once the turn is cancelled, every request is answered `Cancelled`.
    cancelled: bool,
    /// A request was answered `Cancelled` while the turn ran, which
    /// cancels the turn.
    cancels_turn: bool,
    /// A request was refused while the turn ran: by the mode, or by the
    /// owner's verdict (declined, or left unanswered past its expiry).
    refused: bool,
}

impl<'a> Calls<'a> {
    pub(super) fn new(attempt: &'a Attempt<'a>, judged: EffectiveMode, session: &'a v1::SessionId) -> Self {
        Self {
            attempt,
            judged,
            session,
            merged: HashMap::new(),
            recorded: HashMap::new(),
            held: HashMap::new(),
            verdicts: FuturesUnordered::new(),
            asked: 0,
            cancelled: false,
            cancels_turn: false,
            refused: false,
        }
    }

    /// Takes in a new tool call, and records it.
    pub(super) async fn call(&mut self, call: v1::ToolCall, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        let fields = v1::ToolCallUpdateFields::new()
            .kind(call.kind)
            .status(call.status)
            .title(call.title)
            .locations(call.locations)
            .raw_input(call.raw_input);
        self.merge(call.tool_call_id, &fields, events).await
    }

    /// Takes in an update of a tool call, and records what changed.
    pub(super) async fn update(&mut self, update: v1::ToolCallUpdate, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        self.merge(update.tool_call_id, &update.fields, events).await
    }

    async fn merge(&mut self, id: v1::ToolCallId, fields: &v1::ToolCallUpdateFields, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        let call = self.merged.entry(id.clone()).or_default();
        call.merge(fields);
        let activity = call.activity(&id);
        if self.recorded.get(&id) == Some(&activity) {
            return Ok(());
        }
        self.recorded.insert(id, activity.clone());
        events.send(DriverEvent::Activity { call: activity }).await.context("the host stopped listening")
    }

    /// Answers the agent's request for permission: at once when the mode
    /// decides it, or once the owner does.
    pub(super) async fn request(&mut self, request: v1::RequestPermissionRequest, responder: Responder, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        if self.cancelled || request.session_id != *self.session {
            answer(responder, &request.options, Verdict::Cancel);
            return Ok(());
        }
        let id = request.tool_call.tool_call_id.clone();
        self.merge(id.clone(), &request.tool_call.fields, events).await?;
        let call = &self.merged[&id];
        let attempt = self.attempt;
        let operation = Operation { kind: kind_of(call.kind()), locations: &call.locations, target: switch_target(attempt, call) };
        let description = describe(call);
        match agent_disposition(&operation, &self.judged, attempt.reach, &attempt.jail) {
            Disposition::Allow => self.decide(responder, &request.options, &id, description, true, events).await,
            Disposition::Deny => self.decide(responder, &request.options, &id, description, false, events).await,
            Disposition::Ask => {
                self.asked += 1;
                let request_id = format!("acp-{}-{}", self.asked, &blake3::hash(id.0.as_bytes()).to_hex()[..16]);
                let asked = AskedApproval {
                    digest: digest(self.session, &id, call),
                    kind: request_kind(call.kind()),
                    subject: subject(attempt, &request_id, call),
                    id: request_id,
                    description,
                };
                let (tell, verdict) = tokio::sync::oneshot::channel();
                let key = asked.id.clone();
                events.send(DriverEvent::Approval { request: asked, answer: tell }).await.context("the host stopped listening")?;
                self.held.insert(key.clone(), Held { responder, options: request.options });
                self.verdicts.push(async move { (key, verdict.await.unwrap_or(Verdict::Cancel)) }.boxed());
                Ok(())
            }
        }
    }

    async fn decide(&mut self, responder: Responder, options: &[v1::PermissionOption], id: &v1::ToolCallId, description: String, allowed: bool, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        self.cancels_turn |= answer(responder, options, if allowed { Verdict::Allow } else { Verdict::Reject });
        self.refused |= !allowed;
        let decided = DriverEvent::Decided { id: shown(&id.0), description, allowed };
        events.send(decided).await.context("the host stopped listening")
    }

    /// The host's next verdict on a request put to the owner; pending while
    /// none is.
    pub(super) async fn verdict(&mut self) -> (String, Verdict) {
        match self.verdicts.next().await {
            Some(verdict) => verdict,
            None => std::future::pending().await,
        }
    }

    /// Answers the request `id` as the host's `verdict` says.
    pub(super) fn answer(&mut self, id: &str, verdict: Verdict) {
        if let Some(held) = self.held.remove(id) {
            self.cancels_turn |= answer(held.responder, &held.options, verdict);
            self.refused |= verdict == Verdict::Reject;
        }
    }

    /// Whether a request was answered `Cancelled` while the turn ran, so
    /// the turn is to be cancelled.
    pub(super) fn cancels_turn(&self) -> bool {
        self.cancels_turn
    }

    /// Whether a request was refused while the turn ran, which an agent
    /// may answer by ending its turn at once (agy 1.6.4 does).
    pub(super) fn refused(&self) -> bool {
        self.refused
    }

    /// Answers every request still held `Cancelled`, as the protocol
    /// requires before the client cancels the turn or once it ended, and
    /// every request from now on too.
    pub(super) fn cancel(&mut self) {
        self.cancelled = true;
        self.verdicts = FuturesUnordered::new();
        for (_, held) in self.held.drain() {
            answer(held.responder, &held.options, Verdict::Cancel);
        }
    }
}

/// Answers a request with the option `verdict` names: `AllowOnce` to allow
/// (never `AllowAlways`), `RejectOnce` to refuse. When the agent offers no
/// such option, or the turn is cancelled, the request is answered
/// `Cancelled`; whether it was.
pub(super) fn answer(responder: Responder, options: &[v1::PermissionOption], verdict: Verdict) -> bool {
    let wanted = match verdict {
        Verdict::Allow => Some(v1::PermissionOptionKind::AllowOnce),
        Verdict::Reject => Some(v1::PermissionOptionKind::RejectOnce),
        Verdict::Cancel => None,
    };
    let option = wanted.and_then(|kind| options.iter().find(|option| option.kind == kind));
    let outcome = match option {
        Some(option) => v1::RequestPermissionOutcome::Selected(v1::SelectedPermissionOutcome::new(option.option_id.clone())),
        None => v1::RequestPermissionOutcome::Cancelled,
    };
    let cancelled = outcome == v1::RequestPermissionOutcome::Cancelled;
    if let Err(error) = responder.respond(v1::RequestPermissionResponse::new(outcome)) {
        tracing::debug!(%error, "the agent's permission request could not be answered");
    }
    cancelled
}

fn kind_of(kind: v1::ToolKind) -> OperationKind {
    match kind {
        v1::ToolKind::Read => OperationKind::Read,
        v1::ToolKind::Search => OperationKind::Search,
        v1::ToolKind::Think => OperationKind::Think,
        v1::ToolKind::Edit => OperationKind::Edit,
        v1::ToolKind::Delete => OperationKind::Delete,
        v1::ToolKind::Move => OperationKind::Move,
        v1::ToolKind::Execute => OperationKind::Execute,
        v1::ToolKind::Fetch => OperationKind::Fetch,
        v1::ToolKind::SwitchMode => OperationKind::SwitchMode,
        _ => OperationKind::Other,
    }
}

fn request_kind(kind: v1::ToolKind) -> RequestKind {
    match kind {
        v1::ToolKind::Edit | v1::ToolKind::Delete | v1::ToolKind::Move => RequestKind::FileChange,
        v1::ToolKind::Execute => RequestKind::Command,
        _ => RequestKind::Permission,
    }
}

/// For a mode switch, the narrowest row the entry maps the agent's target
/// mode from, when its input names the target.
fn switch_target(attempt: &Attempt<'_>, call: &Call) -> Option<ModeRow> {
    if call.kind() != v1::ToolKind::SwitchMode {
        return None;
    }
    let input = call.raw_input.as_ref()?;
    let target = ["modeId", "mode_id", "mode"].iter().find_map(|key| input.get(key).and_then(Value::as_str))?;
    super::narrowest_row(attempt.modes, target)
}

/// The call's locations, each as it resolves where it can, sorted.
fn resolved(call: &Call) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = call.locations.iter().map(|path| canonical(path).unwrap_or_else(|| path.clone())).collect();
    paths.sort();
    paths
}

/// The digest of the exact operation a request releases: in this session,
/// this tool call, of this kind, on these paths, with this input.
fn digest(session: &v1::SessionId, id: &v1::ToolCallId, call: &Call) -> String {
    let fact = json!([session.0, id.0, name(call.kind()), resolved(call), call.raw_input]);
    blake3::hash(fact.to_string().as_bytes()).to_hex().to_string()
}

/// What a request is about across the session, so the owner's acceptance
/// for the session matches the same request again: the agent, the kind, the
/// workspace it runs in, the paths, the input and the title, but neither the
/// session nor the call. The workspace keeps one topic's consent from
/// covering the same command in another topic's workspace (§3.3). A request
/// that does not say what it acts on is about itself alone, by the attempt
/// and the id the host gave the request (`request`), never by the agent's
/// id for the call, which a later turn of the session may reuse: the
/// owner's acceptance for the session then covers no other request.
fn subject(attempt: &Attempt<'_>, request: &str, call: &Call) -> String {
    let fact = match identifies(call) {
        true => json!([attempt.cwd, resolved(call), call.raw_input, call.title]),
        false => json!(["itself", attempt.attempt_id, request]),
    };
    format!("{}:{}:{}", attempt.agent, name(call.kind()), blake3::hash(fact.to_string().as_bytes()).to_hex())
}

/// Whether a request says what it acts on, so that a consent to it may
/// cover the same request again: by a non-empty input, or, for a read or a
/// file change, by the paths it names. A command, a fetch or any other
/// operation known only by its title, and perhaps its directory, could be
/// any of them: "Run command" with no input would cover `rm -rf` too.
fn identifies(call: &Call) -> bool {
    let input = call.raw_input.as_ref().is_some_and(|input| match input {
        Value::Null => false,
        Value::Object(fields) => !fields.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::String(text) => !text.trim().is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    });
    let by_paths = !call.locations.is_empty()
        && matches!(call.kind(), v1::ToolKind::Read | v1::ToolKind::Search | v1::ToolKind::Edit | v1::ToolKind::Delete | v1::ToolKind::Move);
    input || by_paths
}

/// How the owner sees a request: its title, kind and paths.
fn describe(call: &Call) -> String {
    let mut parts = vec![call.title.clone(), name(call.kind())];
    parts.extend(call.locations.iter().map(|path| path.display().to_string()));
    let described = parts.into_iter().filter(|part| !part.trim().is_empty()).collect::<Vec<_>>().join(" · ");
    shown(&described)
}

/// `text` without control characters, cut to `SHOWN` characters.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(SHOWN).collect()
}

/// How the protocol names a kind or a status.
fn name(value: impl serde::Serialize) -> String {
    serde_json::to_value(value).ok().and_then(|value| value.as_str().map(str::to_owned)).unwrap_or_default()
}
