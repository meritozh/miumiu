//! What Codex asks the client during a turn, and how each request is
//! answered (design §6.4). An approval is judged as an operation of an agent
//! outside the daemon (`permission::agent_disposition`) at the attempt's
//! mode: allowed or refused at once, or put to the owner through the host,
//! which first allows what the owner accepted for the session (`subject`).
//! Codex's own session cache dies with each attempt's process (R20), so a
//! consent for the session is MiuMiu's, and Codex is only ever told
//! `accept`. An MCP server's elicitation and a tool's request for input get
//! typed refusals, never "method not found", which would break the owner's
//! MCP servers (O3); a request the driver does not serve gets -32601.
use super::{
    protocol::{
        ApprovalAnswer, CommandApproval, CommandApprovalKind, Decision, ElicitationAnswer, FileChangeApproval, FileUpdateChange, LegacyApprovalAnswer,
        LegacyCommandApproval, LegacyPatchApproval, NetworkProtocol, PatchChangeKind, PermissionProfile, PermissionsAnswer, PermissionsApproval,
        RequestId, ReviewDecision, ServerRequest, UserInputAnswer,
    },
    turn::Attempt,
    wire::Wire,
};
use crate::harness::{
    driver::{AskedApproval, DriverEvent, Verdict},
    permission::{agent_disposition, canonical, Disposition, Operation, OperationKind},
};
use anyhow::{Context, Result};
use futures::{future::BoxFuture, stream::FuturesUnordered, FutureExt, StreamExt};
use miumiu_contracts::permission::RequestKind;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use tokio::sync::mpsc;

/// The longest description recorded or shown to the owner.
const SHOWN: usize = 512;

/// The thread and turn an attempt runs as, once Codex named them.
#[derive(Clone, Copy)]
pub(super) struct Ours<'a> {
    pub thread: &'a str,
    pub turn: &'a str,
}

/// How a held request is answered once the owner decides.
enum Reply {
    /// A command or file-change approval: accept, decline or cancel.
    Decision,
    /// A request for permissions, granted as asked for the turn or not at all.
    Permissions(PermissionProfile),
    /// A v1 approval: approved, denied, or abort.
    Legacy,
}

/// One approval as the driver judges it and shows it.
struct Approval {
    thread: String,
    /// Absent from a v1 approval, which names only the thread.
    turn: Option<String>,
    /// The item and, for a later approval of the same item, its own id.
    item: String,
    approval: Option<String>,
    kind: OperationKind,
    /// The paths it acts on, resolved where they resolve.
    locations: Vec<PathBuf>,
    request_kind: RequestKind,
    /// What a consent for the session to it covers; none when it covers
    /// only this request.
    about: Option<Value>,
    description: String,
    reply: Reply,
}

/// The requests of one turn, and those put to the owner that Codex waits on.
pub(super) struct Requests<'a> {
    attempt: &'a Attempt<'a>,
    /// The changes of each `fileChange` item, from its `item/started`: its
    /// approval names only the item.
    changes: HashMap<String, Vec<FileUpdateChange>>,
    held: HashMap<String, (RequestId, Reply)>,
    verdicts: FuturesUnordered<BoxFuture<'static, (String, Verdict)>>,
    /// How many requests were put to the owner, which numbers the next.
    asked: u64,
    /// Once the turn is being interrupted, every request is cancelled.
    cancelled: bool,
    /// The owner cancelled a request, which cancels the turn.
    cancels_turn: bool,
}

impl<'a> Requests<'a> {
    pub(super) fn new(attempt: &'a Attempt<'a>) -> Self {
        Self {
            attempt,
            changes: HashMap::new(),
            held: HashMap::new(),
            verdicts: FuturesUnordered::new(),
            asked: 0,
            cancelled: false,
            cancels_turn: false,
        }
    }

    /// Keeps the changes of the `fileChange` item `id` for its approval.
    pub(super) fn changes(&mut self, id: String, changes: Vec<FileUpdateChange>) {
        self.changes.insert(id, changes);
    }

    /// Answers Codex's request `id`: at once, or, put to the owner, once the
    /// host's verdict comes (`verdict`). An approval outside `ours` (none
    /// before the turn started) is refused.
    pub(super) async fn take(&mut self, wire: &mut Wire, id: RequestId, request: ServerRequest, ours: Option<Ours<'_>>, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        let approval = match request {
            ServerRequest::Elicitation(asked) => {
                wire.answer(&id, &ElicitationAnswer::DECLINE).await?;
                let message = asked.message.unwrap_or_default();
                let description = format!("the MCP server {} asked for input: {message}", asked.server_name);
                return decided(events, format!("elicitation/{}", asked.server_name), &description, false).await;
            }
            ServerRequest::UserInput(asked) => {
                wire.answer(&id, &UserInputAnswer::default()).await?;
                return decided(events, format!("input/{}", asked.item_id), "a tool asked for the owner's input", false).await;
            }
            ServerRequest::CommandApproval(asked) => self.command(asked),
            ServerRequest::FileChangeApproval(asked) => self.file_change(asked),
            ServerRequest::PermissionsApproval(asked) => self.permissions(asked),
            ServerRequest::LegacyCommandApproval(asked) => self.legacy_command(asked),
            ServerRequest::LegacyPatchApproval(asked) => self.legacy_patch(asked),
            refused @ (ServerRequest::Unsupported { .. } | ServerRequest::Malformed { .. }) => {
                let error = refused.refusal().expect("an unserved request has its refusal");
                return wire.refuse(&id, &error).await;
            }
        };
        let in_turn = ours.is_some_and(|ours| approval.thread == ours.thread && approval.turn.as_deref().is_none_or(|turn| turn == ours.turn));
        if self.cancelled || !in_turn {
            let verdict = if self.cancelled { Verdict::Cancel } else { Verdict::Reject };
            answer(wire, &id, &approval.reply, verdict).await?;
            return decided(events, approval.item.clone(), &approval.description, false).await;
        }
        let attempt = self.attempt;
        let operation = Operation { kind: approval.kind, locations: &approval.locations, target: None };
        match agent_disposition(&operation, &attempt.mode, attempt.reach, &attempt.jail) {
            Disposition::Allow => {
                answer(wire, &id, &approval.reply, Verdict::Allow).await?;
                decided(events, approval.item.clone(), &approval.description, true).await
            }
            Disposition::Deny => {
                answer(wire, &id, &approval.reply, Verdict::Reject).await?;
                decided(events, approval.item.clone(), &approval.description, false).await
            }
            Disposition::Ask => self.ask(id, approval, events).await,
        }
    }

    /// Puts `approval` to the owner through the host and holds Codex's
    /// request until the verdict comes.
    async fn ask(&mut self, id: RequestId, approval: Approval, events: &mpsc::Sender<DriverEvent>) -> Result<()> {
        self.asked += 1;
        let named = format!("{}/{}", approval.item, approval.approval.as_deref().unwrap_or(""));
        let request_id = format!("codex-{}-{}", self.asked, &blake3::hash(named.as_bytes()).to_hex()[..16]);
        let kind = name(approval.request_kind);
        let about = approval.about.clone().unwrap_or_else(|| json!(["itself", self.attempt.attempt_id, request_id]));
        let fact = json!([approval.thread, approval.turn, approval.item, approval.approval, kind, approval.locations, about]);
        let asked = AskedApproval {
            digest: digest(&fact),
            kind: approval.request_kind,
            subject: format!("codex:{kind}:{}", digest(&about)),
            id: request_id.clone(),
            description: approval.description,
        };
        let (tell, verdict) = tokio::sync::oneshot::channel();
        events.send(DriverEvent::Approval { request: asked, answer: tell }).await.context("the host stopped listening")?;
        self.held.insert(request_id.clone(), (id, approval.reply));
        self.verdicts.push(async move { (request_id, verdict.await.unwrap_or(Verdict::Cancel)) }.boxed());
        Ok(())
    }

    /// The host's next verdict on a request put to the owner; pending while
    /// none is.
    pub(super) async fn verdict(&mut self) -> (String, Verdict) {
        match self.verdicts.next().await {
            Some(verdict) => verdict,
            None => std::future::pending().await,
        }
    }

    /// Answers the held request `key` as the host's `verdict` says.
    pub(super) async fn decide(&mut self, wire: &mut Wire, key: &str, verdict: Verdict) -> Result<()> {
        let Some((id, reply)) = self.held.remove(key) else { return Ok(()) };
        self.cancels_turn |= verdict == Verdict::Cancel;
        answer(wire, &id, &reply, verdict).await
    }

    /// Whether the owner cancelled a request, so the turn is to be
    /// interrupted.
    pub(super) fn cancels_turn(&self) -> bool {
        self.cancels_turn
    }

    /// Cancels every request still held, and every request from now on: the
    /// turn is being interrupted, or it ended.
    pub(super) async fn cancel(&mut self, wire: &mut Wire) -> Result<()> {
        self.cancelled = true;
        self.verdicts = FuturesUnordered::new();
        for (_, (id, reply)) in self.held.drain() {
            answer(wire, &id, &reply, Verdict::Cancel).await?;
        }
        Ok(())
    }

    /// A command approval: about the command, its directory, what is asked
    /// (running it, or input to it) and the host it would reach. A request
    /// for a host carries no command or directory, so it is about the host.
    /// A later approval of the same item (a retry outside the sandbox, a
    /// subcommand), one that says neither command nor host, or one whose
    /// kind or protocol MiuMiu cannot tell covers only itself.
    fn command(&self, asked: CommandApproval) -> Approval {
        let network = asked.network_approval_context.as_ref();
        let identified = asked.approval_id.is_none()
            && (asked.command.is_some() || network.is_some())
            && asked.kind != CommandApprovalKind::Unknown
            && network.is_none_or(|host| host.protocol != NetworkProtocol::Unknown);
        let host = network.map(|host| json!([host.host, name(host.protocol)]));
        let about = identified.then(|| json!([name(asked.kind), asked.command, asked.cwd, host]));
        let what = match (network, asked.kind) {
            (Some(host), _) => format!("reach {} over {}", host.host, name(host.protocol)),
            (None, CommandApprovalKind::WriteStdin) => format!("send input to `{}`", asked.command.as_deref().unwrap_or("a command")),
            (None, _) => format!("run `{}`", asked.command.as_deref().unwrap_or("a command")),
        };
        let place = asked.cwd.as_deref().map(|cwd| format!(" in {cwd}")).unwrap_or_default();
        Approval {
            kind: if network.is_some() { OperationKind::Fetch } else { OperationKind::Execute },
            locations: asked.cwd.iter().map(|cwd| self.resolved(cwd)).collect(),
            request_kind: RequestKind::Command,
            about,
            description: shown(&format!("{what}{place}{}", because(asked.reason.as_deref()))),
            reply: Reply::Decision,
            thread: asked.thread_id,
            turn: Some(asked.turn_id),
            item: asked.item_id,
            approval: asked.approval_id,
        }
    }

    /// A file-change approval names only its item; the changes come from the
    /// item's `item/started`. It is about the workspace and each changed
    /// path, resolved and sorted, with what is done to it; without the item,
    /// with no change or with a change MiuMiu cannot tell, only itself.
    fn file_change(&self, asked: FileChangeApproval) -> Approval {
        let changes = self.changes.get(&asked.item_id).map(Vec::as_slice).unwrap_or_default();
        let mut changed: Vec<(PathBuf, Value)> = Vec::new();
        let mut known = !changes.is_empty();
        for change in changes {
            let (kind, moved) = match &change.kind {
                PatchChangeKind::Add => ("add", None),
                PatchChangeKind::Delete => ("delete", None),
                PatchChangeKind::Update { move_path } => ("update", move_path.as_deref()),
                PatchChangeKind::Unknown => {
                    known = false;
                    ("unknown", None)
                }
            };
            changed.push((self.resolved(&change.path), json!(kind)));
            if let Some(moved) = moved {
                changed.push((self.resolved(moved), json!("moved here")));
            }
        }
        changed.sort_by(|a, b| a.0.cmp(&b.0));
        let listed = changed.iter().map(|(path, kind)| format!("{} ({})", path.display(), kind.as_str().unwrap_or_default())).collect::<Vec<_>>().join(", ");
        let what = if listed.is_empty() { "change files Codex did not name".to_owned() } else { format!("change {listed}") };
        Approval {
            kind: OperationKind::Edit,
            locations: changed.iter().map(|(path, _)| path.clone()).collect(),
            request_kind: RequestKind::FileChange,
            about: known.then(|| json!([self.attempt.cwd, changed])),
            description: shown(&format!("{what}{}", because(asked.reason.as_deref()))),
            reply: Reply::Decision,
            thread: asked.thread_id,
            turn: Some(asked.turn_id),
            item: asked.item_id,
            approval: None,
        }
    }

    /// A request for more access than the sandbox gives, about its directory
    /// and the access asked; one for network access is a fetch.
    fn permissions(&self, asked: PermissionsApproval) -> Approval {
        let network = asked.permissions.network.as_ref().is_some_and(|network| !network.is_null());
        let granted = serde_json::to_value(&asked.permissions).unwrap_or(Value::Null);
        Approval {
            kind: if network { OperationKind::Fetch } else { OperationKind::Other },
            locations: vec![self.resolved(&asked.cwd)],
            request_kind: RequestKind::Permission,
            about: Some(json!([asked.cwd, granted])),
            description: shown(&format!("grant {granted} in {}{}", asked.cwd, because(asked.reason.as_deref()))),
            reply: Reply::Permissions(asked.permissions),
            thread: asked.thread_id,
            turn: Some(asked.turn_id),
            item: asked.item_id,
            approval: None,
        }
    }

    /// The v1 command approval, judged as the v2 one.
    fn legacy_command(&self, asked: LegacyCommandApproval) -> Approval {
        let command = asked.command.join(" ");
        Approval {
            kind: OperationKind::Execute,
            locations: vec![self.resolved(&asked.cwd)],
            request_kind: RequestKind::Command,
            about: asked.approval_id.is_none().then(|| json!(["command", asked.command, asked.cwd])),
            description: shown(&format!("run `{command}` in {}{}", asked.cwd, because(asked.reason.as_deref()))),
            reply: Reply::Legacy,
            thread: asked.conversation_id,
            turn: None,
            item: asked.call_id,
            approval: asked.approval_id,
        }
    }

    /// The v1 file-change approval, judged as the v2 one; it names its paths
    /// itself.
    fn legacy_patch(&self, asked: LegacyPatchApproval) -> Approval {
        let mut paths: Vec<PathBuf> = asked.file_changes.keys().map(|path| self.resolved(path)).collect();
        paths.sort();
        let listed = paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ");
        Approval {
            kind: OperationKind::Edit,
            about: (!paths.is_empty()).then(|| json!([self.attempt.cwd, paths, asked.file_changes])),
            locations: paths,
            request_kind: RequestKind::FileChange,
            description: shown(&format!("change {listed}{}", because(asked.reason.as_deref()))),
            reply: Reply::Legacy,
            thread: asked.conversation_id,
            turn: None,
            item: asked.call_id,
            approval: None,
        }
    }

    /// Where `path` resolves: against the workspace when relative, through
    /// its symbolic links where it exists. A path that does not resolve is
    /// kept as Codex wrote it, which the disposition does not take as inside.
    fn resolved(&self, path: &str) -> PathBuf {
        let path = Path::new(path);
        let absolute = if path.is_absolute() { path.to_owned() } else { self.attempt.cwd.join(path) };
        canonical(&absolute).unwrap_or(absolute)
    }
}

/// Answers Codex's request `id`, held as `reply`, as `verdict` says. A v1
/// approval cancelled is aborted; a refused request for permissions grants
/// nothing.
async fn answer(wire: &mut Wire, id: &RequestId, reply: &Reply, verdict: Verdict) -> Result<()> {
    match reply {
        Reply::Decision => {
            let decision = match verdict {
                Verdict::Allow => Decision::Accept,
                Verdict::Reject => Decision::Decline,
                Verdict::Cancel => Decision::Cancel,
            };
            wire.answer(id, &ApprovalAnswer { decision }).await
        }
        Reply::Permissions(asked) => {
            let granted = if verdict == Verdict::Allow { asked.clone() } else { PermissionProfile::default() };
            wire.answer(id, &PermissionsAnswer::for_turn(granted)).await
        }
        Reply::Legacy => {
            let decision = match verdict {
                Verdict::Allow => ReviewDecision::Approved,
                Verdict::Reject => ReviewDecision::Denied { rejection: "MiuMiu declined it".into() },
                Verdict::Cancel => ReviewDecision::Abort,
            };
            wire.answer(id, &LegacyApprovalAnswer { decision }).await
        }
    }
}

/// Answers a request outside any attempt's turn, as while a thread is read
/// back after a restart: every approval refused, an elicitation declined, a
/// request for input left without answers, the rest refused as unserved.
pub(super) async fn refuse(wire: &mut Wire, id: RequestId, request: ServerRequest) -> Result<()> {
    match request {
        ServerRequest::CommandApproval(_) | ServerRequest::FileChangeApproval(_) => answer(wire, &id, &Reply::Decision, Verdict::Reject).await,
        ServerRequest::PermissionsApproval(_) => answer(wire, &id, &Reply::Permissions(PermissionProfile::default()), Verdict::Reject).await,
        ServerRequest::LegacyCommandApproval(_) | ServerRequest::LegacyPatchApproval(_) => answer(wire, &id, &Reply::Legacy, Verdict::Reject).await,
        ServerRequest::Elicitation(_) => wire.answer(&id, &ElicitationAnswer::DECLINE).await,
        ServerRequest::UserInput(_) => wire.answer(&id, &UserInputAnswer::default()).await,
        unserved @ (ServerRequest::Unsupported { .. } | ServerRequest::Malformed { .. }) => {
            wire.refuse(&id, &unserved.refusal().expect("an unserved request has its refusal")).await
        }
    }
}

/// Records a request the driver answered by itself.
async fn decided(events: &mpsc::Sender<DriverEvent>, id: String, description: &str, allowed: bool) -> Result<()> {
    let decided = DriverEvent::Decided { id: shown(&id), description: shown(description), allowed };
    events.send(decided).await.context("the host stopped listening")
}

fn because(reason: Option<&str>) -> String {
    reason.filter(|reason| !reason.trim().is_empty()).map(|reason| format!(": {reason}")).unwrap_or_default()
}

fn digest(fact: &Value) -> String {
    blake3::hash(fact.to_string().as_bytes()).to_hex().to_string()
}

/// `text` without control characters, cut to `SHOWN` characters.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(SHOWN).collect()
}

/// How the protocol, or MiuMiu's request kinds, name a value.
fn name(value: impl serde::Serialize) -> String {
    serde_json::to_value(value).ok().and_then(|value| value.as_str().map(str::to_owned)).unwrap_or_default()
}
