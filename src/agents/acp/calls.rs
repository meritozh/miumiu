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
use crate::kernel::ports::{AskedApproval, Observed, ToolActivity, Verdict};
use crate::tools::sandbox::canonical;
use acp_core::{acp_v2, schema as v2};
use anyhow::{Context, Result};
use futures::{future::BoxFuture, stream::FuturesUnordered, FutureExt, StreamExt};
use miumiu_core::entry::{ApprovalBody, ApprovalReason, ApprovalRequest};
use miumiu_core::permission::{
    agent_disposition, Disposition, EffectiveMode, ModeRow, Operation, OperationKind, RequestKind,
};
use serde_json::{json, Value};
use std::{collections::HashMap, path::PathBuf};
use tokio::sync::mpsc;

/// The longest title or description recorded or shown to the owner.
const SHOWN: usize = 512;
/// The most locations of one tool call that are recorded.
const RECORDED_LOCATIONS: usize = 32;

/// The responder of a permission request the agent waits on.
pub(super) type Responder = acp_v2::Responder<v2::RequestPermissionResponse>;

/// What has been reported of one tool call so far.
#[derive(Default)]
struct Call {
    kind: Option<v2::ToolKind>,
    title: String,
    status: Option<v2::ToolCallStatus>,
    locations: Vec<PathBuf>,
    raw_input: Option<Value>,
}

/// Output chunks have no bearing on activity or the next permission.
/// An explicit null is still a change to the merged call.
pub(super) fn output_only(patch: &v2::ToolCallUpdate) -> bool {
    (!patch.raw_output.is_undefined() || !patch.content.is_undefined())
        && patch.kind.is_undefined()
        && patch.status.is_undefined()
        && patch.title.is_undefined()
        && patch.locations.is_undefined()
        && patch.raw_input.is_undefined()
}

impl Call {
    fn merge(&mut self, fields: v2::ToolCallUpdate) {
        if !fields.kind.is_undefined() {
            self.kind = fields.kind.take();
        }
        if !fields.status.is_undefined() {
            self.status = fields.status.take();
        }
        if !fields.title.is_undefined() {
            self.title = fields.title.take().unwrap_or_default();
        }
        if !fields.locations.is_undefined() {
            self.locations = fields
                .locations
                .take()
                .unwrap_or_default()
                .into_iter()
                .map(|location| location.path.into_inner())
                .collect();
        }
        if !fields.raw_input.is_undefined() {
            self.raw_input = fields.raw_input.take();
        }
    }

    fn kind(&self) -> v2::ToolKind {
        self.kind.clone().unwrap_or_default()
    }

    /// How the host records the call.
    fn activity(&self, id: &v2::ToolCallId) -> ToolActivity {
        ToolActivity {
            id: shown(&id.0),
            kind: name(self.kind()),
            title: shown(&self.title),
            status: self.status.as_ref().map(name).unwrap_or_else(|| "pending".into()),
            locations: self.locations.iter().take(RECORDED_LOCATIONS).cloned().collect(),
        }
    }
}

/// A request the owner decides, and how its agent waits.
struct Held {
    responder: Responder,
    options: Vec<v2::PermissionOption>,
}

pub(super) struct Calls<'a> {
    attempt: &'a Attempt<'a>,
    /// The mode requests are judged at: the attempt's, or approval-required
    /// when the agent did not offer the session mode it maps to.
    judged: EffectiveMode,
    session: &'a v2::SessionId,
    merged: HashMap<v2::ToolCallId, Call>,
    /// What was last recorded of each call.
    recorded: HashMap<v2::ToolCallId, ToolActivity>,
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
    pub(super) fn new(attempt: &'a Attempt<'a>, judged: EffectiveMode, session: &'a v2::SessionId) -> Self {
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

    pub(super) async fn update(&mut self, fields: v2::ToolCallUpdate, events: &mpsc::Sender<Observed>) -> Result<()> {
        let id = fields.tool_call_id.clone();
        let call = self.merged.entry(id.clone()).or_default();
        call.merge(fields);
        let activity = call.activity(&id);
        if self.recorded.get(&id) == Some(&activity) {
            return Ok(());
        }
        self.recorded.insert(id, activity.clone());
        events
            .send(Observed::Activity { call: activity })
            .await
            .context("the host stopped listening")
    }

    /// Answers the agent's request for permission: at once when the mode
    /// decides it, or once the owner does.
    pub(super) async fn request(
        &mut self,
        request: v2::RequestPermissionRequest,
        responder: Responder,
        events: &mpsc::Sender<Observed>,
    ) -> Result<()> {
        if self.cancelled || request.session_id != *self.session {
            answer(responder, &request.options, Verdict::Cancel);
            return Ok(());
        }
        let command = match &request.subject {
            Some(v2::RequestPermissionSubject::Command(cmd)) => {
                let sanitized: String = cmd
                    .command
                    .chars()
                    .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                    .collect();
                Some(ApprovalBody::command(sanitized))
            }
            _ => None,
        };
        let update = match request.subject {
            Some(v2::RequestPermissionSubject::ToolCall(subject)) => subject.tool_call,
            Some(v2::RequestPermissionSubject::Command(command)) => {
                let id = command
                    .tool_call_id
                    .clone()
                    .unwrap_or_else(|| v2::ToolCallId::new(uuid::Uuid::new_v4().to_string()));
                // The cwd adds a location. It cannot erase a protected
                // target announced by an earlier update for this call.
                let mut paths = self.merged.get(&id).map(|call| call.locations.clone()).unwrap_or_default();
                let cwd = command.cwd.into_inner();
                if !paths.contains(&cwd) {
                    paths.push(cwd.clone());
                }
                v2::ToolCallUpdate::new(id)
                    .kind(v2::ToolKind::Execute)
                    .title(command.command.clone())
                    .locations(paths.into_iter().map(v2::ToolCallLocation::new).collect::<Vec<_>>())
                    .raw_input(json!({"command": command.command, "cwd": cwd}))
            }
            _ => {
                self.cancels_turn = answer(responder, &request.options, Verdict::Cancel);
                return Ok(());
            }
        };
        let id = update.tool_call_id.clone();
        self.update(update, events).await?;
        let call = &self.merged[&id];
        let attempt = self.attempt;
        let locations: Vec<_> = call.locations.iter().map(|path| canonical(path)).collect();
        let operation = Operation {
            kind: kind_of(call.kind()),
            locations: &locations,
            target: switch_target(attempt, call),
        };
        let description = describe(call);
        match agent_disposition(&operation, &self.judged, attempt.reach, &attempt.jail) {
            Disposition::Allow => self.decide(responder, &request.options, &id, description, true, events).await,
            Disposition::Deny => {
                self.decide(responder, &request.options, &id, description, false, events)
                    .await
            }
            Disposition::Ask => {
                self.asked += 1;
                let request_id = format!("acp-{}-{}", self.asked, &blake3::hash(id.0.as_bytes()).to_hex()[..16]);
                let paths = approval_paths(call, locations);
                let asked = AskedApproval {
                    digest: digest(self.session, &id, call, &paths),
                    subject: identifies(call).then(|| subject(attempt, call, &paths)),
                    request: ApprovalRequest {
                        kind: request_kind(call.kind()),
                        action: match shown(&call.title).trim() {
                            "" => name(call.kind()),
                            title => title.to_owned(),
                        },
                        body: command.or_else(|| input_value(call).map(|value| ApprovalBody::input(value.to_string()))),
                        paths,
                        reason: ApprovalReason::AgentRequest,
                    },
                    id: request_id,
                    description,
                };
                let (tell, verdict) = tokio::sync::oneshot::channel();
                let key = asked.id.clone();
                events
                    .send(Observed::Permission {
                        ask: asked,
                        answer: tell,
                    })
                    .await
                    .context("the host stopped listening")?;
                self.held.insert(
                    key.clone(),
                    Held {
                        responder,
                        options: request.options,
                    },
                );
                self.verdicts
                    .push(async move { (key, verdict.await.unwrap_or(Verdict::Cancel)) }.boxed());
                Ok(())
            }
        }
    }

    async fn decide(
        &mut self,
        responder: Responder,
        options: &[v2::PermissionOption],
        id: &v2::ToolCallId,
        description: String,
        allowed: bool,
        events: &mpsc::Sender<Observed>,
    ) -> Result<()> {
        self.cancels_turn |= answer(responder, options, if allowed { Verdict::Allow } else { Verdict::Reject });
        self.refused |= !allowed;
        let decided = Observed::Decided {
            id: shown(&id.0),
            description,
            allowed: allowed && !self.cancels_turn,
        };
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

// A transport error (including loss in the inbox) also ends every responder.
impl Drop for Calls<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Answers a request with the option `verdict` names: `AllowOnce` to allow
/// (never `AllowAlways`), `RejectOnce` to refuse. When the agent offers no
/// such option, or the turn is cancelled, the request is answered
/// `Cancelled`; whether it was.
pub(super) fn answer(responder: Responder, options: &[v2::PermissionOption], verdict: Verdict) -> bool {
    let wanted = match verdict {
        Verdict::Allow => Some(v2::PermissionOptionKind::AllowOnce),
        Verdict::Reject => Some(v2::PermissionOptionKind::RejectOnce),
        Verdict::Cancel => None,
    };
    let option = wanted.and_then(|kind| options.iter().find(|option| option.kind == kind));
    let outcome = match option {
        Some(option) => v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new(option.option_id.clone())),
        None => v2::RequestPermissionOutcome::Cancelled(v2::CancelledPermissionOutcome::new()),
    };
    let cancelled = option.is_none();
    if let Err(error) = responder.respond(v2::RequestPermissionResponse::new(outcome)) {
        tracing::debug!(%error, "the agent's permission request could not be answered");
    }
    cancelled
}

fn kind_of(kind: v2::ToolKind) -> OperationKind {
    match kind {
        v2::ToolKind::Read => OperationKind::Read,
        v2::ToolKind::Search => OperationKind::Search,
        v2::ToolKind::Think => OperationKind::Think,
        v2::ToolKind::Edit => OperationKind::Edit,
        v2::ToolKind::Delete => OperationKind::Delete,
        v2::ToolKind::Move => OperationKind::Move,
        v2::ToolKind::Execute => OperationKind::Execute,
        v2::ToolKind::Fetch => OperationKind::Fetch,
        v2::ToolKind::SwitchMode => OperationKind::SwitchMode,
        _ => OperationKind::Other,
    }
}

fn request_kind(kind: v2::ToolKind) -> RequestKind {
    match kind {
        v2::ToolKind::Edit | v2::ToolKind::Delete | v2::ToolKind::Move => RequestKind::FileChange,
        v2::ToolKind::Execute => RequestKind::Command,
        _ => RequestKind::Permission,
    }
}

/// For a mode switch, the narrowest row the entry maps the agent's target
/// mode from, when its input names the target.
fn switch_target(attempt: &Attempt<'_>, call: &Call) -> Option<ModeRow> {
    if call.kind() != v2::ToolKind::SwitchMode {
        return None;
    }
    let input = call.raw_input.as_ref()?;
    let target = ["modeId", "mode_id", "mode"]
        .iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))?;
    super::spec::narrowest_row(attempt.modes?, target)
}

/// Bind both approval keys to the paths judged above. Keep the original
/// name for each unresolved path, and ignore the order of locations.
fn approval_paths(call: &Call, locations: Vec<Option<PathBuf>>) -> Vec<PathBuf> {
    let mut paths: Vec<_> = locations
        .into_iter()
        .zip(&call.locations)
        .map(|(resolved, original)| resolved.unwrap_or_else(|| original.clone()))
        .collect();
    paths.sort();
    paths
}

/// The digest of the exact operation a request releases: in this session,
/// this tool call, of this kind, on these paths, with this input.
fn digest(session: &v2::SessionId, id: &v2::ToolCallId, call: &Call, paths: &[PathBuf]) -> String {
    let fact = json!([session.0, id.0, name(call.kind()), paths, call.raw_input]);
    blake3::hash(fact.to_string().as_bytes()).to_hex().to_string()
}

/// What a request is about across the session, so the owner's acceptance
/// for the session matches the same request again: the agent, the kind, the
/// workspace it runs in, the paths, the input and the title, but neither the
/// session nor the call. Consent in one workspace does not cover the
/// same command in a different workspace (§3.3).
fn subject(attempt: &Attempt<'_>, call: &Call, paths: &[PathBuf]) -> String {
    let fact = json!([attempt.cwd, paths, call.raw_input, call.title]);
    format!(
        "{}:{}:{}",
        attempt.agent,
        name(call.kind()),
        blake3::hash(fact.to_string().as_bytes()).to_hex()
    )
}

/// Whether a request says what it acts on, so that a consent to it may
/// cover the same request again: by a non-empty input, or, for a read or a
/// file change, by the paths it names. A command, a fetch or any other
/// operation known only by its title, and perhaps its directory, could be
/// any of them: "Run command" with no input would cover `rm -rf` too.
fn identifies(call: &Call) -> bool {
    let by_paths = !call.locations.is_empty()
        && matches!(
            call.kind(),
            v2::ToolKind::Read | v2::ToolKind::Search | v2::ToolKind::Edit | v2::ToolKind::Delete | v2::ToolKind::Move
        );
    input_value(call).is_some() || by_paths
}

fn input_value(call: &Call) -> Option<&Value> {
    call.raw_input.as_ref().filter(|input| match input {
        Value::Null => false,
        Value::Object(fields) => !fields.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::String(text) => !text.trim().is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    })
}

/// How the owner sees a request: its title, kind and paths.
fn describe(call: &Call) -> String {
    let mut parts = vec![call.title.clone(), name(call.kind())];
    parts.extend(call.locations.iter().map(|path| path.display().to_string()));
    let described = parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    shown(&described)
}

/// `text` without control characters, cut to `SHOWN` characters.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(SHOWN).collect()
}

/// How the protocol names a kind or a status.
fn name(value: impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}
