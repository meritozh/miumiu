//! One pure decision per actor command. A ChangeSet contains only the
//! affected rows and append, never a copy of the log. The actor applies it
//! after the store acknowledges the expected revision (including for
//! queue, stop and draft changes which do not advance the log).
use crate::permission::EffectiveMode;
use crate::{
    budget::Budget, entry::*, is_option_choice, render::Compaction, session::*, AgentOptionValue,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

mod children;
pub use children::{delegate, return_child};
mod calls;
pub use calls::args_digest;
mod external;
pub use external::ExternalResult;
mod gates;
pub use gates::{answer_in_tree, resolve_effect, Approval, Reapproval};
mod inputs;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WhenBusy {
    Queue,
    Steer,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub receipt: ReceiptId,
    pub author: Author,
    pub parts: Vec<Part>,
    pub reply_to: Option<Seq>,
    /// Explicit authorization to send this new task alone if the native
    /// session refuses to resume. Never inferred from the wording.
    #[serde(default)]
    pub self_contained: bool,
    pub when_busy: WhenBusy,
    pub budget: Budget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReceiptStatus {
    Pending,
    Accepted(Seq),
    Withdrawn,
    Tombstone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub digest: Digest,
    pub status: ReceiptStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRecord {
    pub turn: Turn,
    pub revision: GateRevision,
    pub ask: Ask,
    pub answer: Option<Answer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnState {
    Running,
    Stopping,
    Ended(Outcome),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingCall {
    Proposed {
        call: CallId,
        tool: String,
        args_digest: Digest,
    },
    InFlight(Intent),
    Child {
        call: CallId,
        session: SessionId,
        lent: BTreeSet<ResourceClaim>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub id: Turn,
    pub state: TurnState,
    pub restarts: u32,
    pub budget: Budget,
    pub claims: BTreeSet<ResourceClaim>,
    pub draft: String,
    pub step: u32,
    pub generating: bool,
    #[serde(default)]
    pub self_contained: bool,
    pub pending: VecDeque<PendingCall>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    pub version: u64,
    /// Projection of the last mode entry. None uses the frozen ceiling.
    #[serde(default)]
    pub mode: Option<EffectiveMode>,
    /// Owner overrides for the next external attempt, independent of the frozen head.
    #[serde(default)]
    pub agent_options: BTreeMap<String, AgentOptionValue>,
    pub seq: Seq,
    pub last_turn: Turn,
    pub queue: VecDeque<Submission>,
    pub grants: BTreeSet<Digest>,
    /// Absence is evidence about the past, never permission to retry.
    pub reapproval: Vec<Reapproval>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    pub head: HeadRecord,
    pub state: SessionState,
    pub turn: Option<TurnRecord>,
    pub receipts: BTreeMap<ReceiptId, Receipt>,
    pub gates: BTreeMap<GateId, GateRecord>,
    pub window: Vec<Record>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Ids {
    pub gate: Option<GateId>,
    pub child: Option<SessionId>,
    pub effect: Option<EffectKey>,
}

#[derive(Debug, Clone, Copy)]
pub struct Supplied {
    pub now_ms: u64,
    pub ids: Ids,
}

#[derive(Debug)]
pub enum Command {
    ChangeMode(EffectiveMode),
    SetAgentOption {
        option: String,
        value: Option<AgentOptionValue>,
    },
    Submit(Submission),
    Withdraw(ReceiptId),
    /// Consume the earliest steer at a safe point, or start the oldest
    /// waiting input when idle.
    Consume,
    Stop,
    Recover,
    Answer(GateId, GateRevision, Answer),
    Resolve(GateId, String, Resolution),
    Observed(Observation),
}

/// Turn identity fences late worker reports after cancellation.
#[derive(Debug)]
pub struct Observation {
    pub turn: Turn,
    pub event: Event,
}

#[derive(Debug)]
pub enum Event {
    Context(ContextKind, String),
    Draft(String),
    Gate(Ask),
    ReserveModel {
        metered: bool,
    },
    Model {
        id: Option<String>,
        items: Vec<ModelItem>,
        usage: Usage,
    },
    Intent(Intent),
    ExternalPrompt {
        intent: Intent,
        input: crate::brief::Disclosure,
        visibility: u64,
    },
    External(ExternalUpdate),
    ExternalEnd(ExternalResult, Usage),
    Tool {
        call: CallId,
        attempt: AttemptNo,
        completion: Completion,
    },
    Child {
        call: CallId,
        brief: String,
    },
    ChildEnd {
        call: CallId,
        session: SessionId,
        outcome: Outcome,
        summary: String,
        artifacts: Vec<BlobRef>,
    },
    /// Settle a reserved maintenance call even when the summary is rejected.
    Maintenance(Usage),
    Compact(Compaction),
    Finish(Outcome, Usage),
}

#[derive(Debug)]
pub enum Completion {
    Ok(String),
    Err(String),
    Interrupted,
    EffectUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeSet {
    pub session: SessionId,
    /// None inserts a new session. Other writes compare this atomically.
    pub expected_version: Option<u64>,
    pub head: Option<HeadRecord>,
    pub state: SessionState,
    pub turn: Option<TurnRecord>,
    pub entries: Vec<Record>,
    pub receipts: BTreeMap<ReceiptId, Receipt>,
    pub gates: BTreeMap<GateId, GateRecord>,
    pub blobs: BTreeMap<BlobRef, Vec<u8>>,
    /// Return this receipt directly, without committing or broadcasting.
    pub replay: Option<Receipt>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Rejection {
    #[error("session revision or turn changed")]
    Stale,
    #[error("receipt already binds a different submission")]
    Conflict,
    #[error("receipt was purged")]
    Gone,
    #[error("invalid input or anchor")]
    InvalidInput,
    #[error("no pending input")]
    NotPending,
    #[error("session is busy")]
    Busy,
    #[error("turn is not running")]
    NotRunning,
    #[error("stale or closed gate")]
    StaleGate,
    #[error("answer does not satisfy this gate")]
    InvalidAnswer,
    #[error("a fresh id is required")]
    MissingId,
    #[error("tool or child does not match the pending call")]
    CallMismatch,
    #[error("dispatch was not authorized")]
    Denied,
    #[error("changing this mode requires a new session")]
    NeedsBranch(EffectiveMode),
    #[error("budget exhausted or unmetered")]
    Exhausted,
    #[error("stale or nonshrinking compaction")]
    InvalidCompaction,
    #[error("sequence exhausted")]
    Overflow,
}

#[derive(Serialize, Deserialize)]
struct ModeChange {
    epoch: HeadEpoch,
    mode: EffectiveMode,
}

impl SessionState {
    /// A fork inherits the mode at its cut, never a later change.
    pub fn mode_at(
        epoch: HeadEpoch,
        records: &[Record],
    ) -> Result<Option<EffectiveMode>, Rejection> {
        records
            .iter()
            .rev()
            .find_map(|record| match &record.entry {
                Entry::Context {
                    kind: ContextKind::ModeChanged,
                    text,
                } => Some(
                    serde_json::from_str::<ModeChange>(text).map_err(|_| Rejection::InvalidInput),
                ),
                _ => None,
            })
            .transpose()
            .map(|change| change.filter(|c| c.epoch == epoch).map(|c| c.mode))
    }
}

impl SessionView {
    pub fn mode(&self) -> EffectiveMode {
        self.state.mode.unwrap_or(self.head.spec.mode_ceiling)
    }

    /// A turn and all its children see only the current authority.
    pub fn effective_spec(&self) -> SessionSpec {
        SessionSpec {
            mode_ceiling: self.mode(),
            ..self.head.spec.clone()
        }
    }

    pub fn new(head: HeadRecord) -> Self {
        Self {
            head,
            state: SessionState::default(),
            turn: None,
            receipts: BTreeMap::new(),
            gates: BTreeMap::new(),
            window: Vec::new(),
        }
    }

    pub fn active(&self) -> Option<&TurnRecord> {
        self.turn
            .as_ref()
            .filter(|t| !matches!(t.state, TurnState::Ended(_)))
    }

    pub fn apply(&mut self, change: ChangeSet) -> Result<(), Rejection> {
        if change.session != self.head.spec.id
            || change.expected_version != Some(self.state.version)
        {
            return Err(Rejection::Stale);
        }
        if change.replay.is_some() {
            return Ok(());
        }
        self.state = change.state;
        self.turn = change.turn;
        self.receipts.extend(change.receipts);
        self.gates.extend(change.gates);
        self.window.extend(change.entries);
        Ok(())
    }
}

impl ChangeSet {
    pub fn open(head: &SessionHead) -> Self {
        Self {
            session: head.spec().id,
            expected_version: None,
            head: Some(head.record().clone()),
            state: SessionState::default(),
            turn: None,
            entries: vec![],
            receipts: BTreeMap::new(),
            gates: BTreeMap::new(),
            blobs: head.blobs().into_iter().collect(),
            replay: None,
        }
    }

    fn pending(view: &SessionView) -> Self {
        Self {
            session: view.head.spec.id,
            expected_version: Some(view.state.version),
            head: None,
            state: view.state.clone(),
            turn: view.turn.clone(),
            entries: vec![],
            receipts: BTreeMap::new(),
            gates: BTreeMap::new(),
            blobs: BTreeMap::new(),
            replay: None,
        }
    }
}

pub fn decide(view: &SessionView, cmd: Command, env: &Supplied) -> Result<ChangeSet, Rejection> {
    decide_in_tree(view, view, cmd, env)
}

/// Child dispatch consults the live root's authority. A child cannot
/// dispatch by presenting just its own (possibly older) session state.
pub fn decide_in_tree(
    view: &SessionView,
    root: &SessionView,
    cmd: Command,
    env: &Supplied,
) -> Result<ChangeSet, Rejection> {
    let mut decision = Decision::new(view, root, env);
    match cmd {
        Command::ChangeMode(mode) => decision.change_mode(mode)?,
        Command::SetAgentOption { option, value } => decision.set_agent_option(option, value)?,
        Command::Submit(input) => decision.submit(input)?,
        Command::Withdraw(id) => decision.withdraw(id)?,
        Command::Consume => decision.consume()?,
        Command::Recover => decision.recover()?,
        Command::Stop => decision.stop()?,
        Command::Answer(id, revision, answer) => decision.answer(id, revision, answer)?,
        Command::Resolve(id, evidence, resolution) => {
            if let Some(target) = decision.resolve(id, evidence, resolution)? {
                // Child resolutions require a second, atomic change on the root.
                if matches!(view.head.spec.kind, SessionKind::Child { .. }) {
                    return Err(Rejection::Denied);
                }
                decision.change.state.require_approval(target);
            }
        }
        Command::Observed(obs) => decision.observe(obs)?,
    }
    decision.into_change()
}

struct Decision<'a> {
    root: &'a SessionView,
    view: &'a SessionView,
    env: &'a Supplied,
    change: ChangeSet,
}

impl<'a> Decision<'a> {
    fn new(view: &'a SessionView, root: &'a SessionView, env: &'a Supplied) -> Self {
        Self {
            view,
            root,
            env,
            change: ChangeSet::pending(view),
        }
    }

    fn into_change(mut self) -> Result<ChangeSet, Rejection> {
        if self.change.replay.is_none() {
            self.change.state.version = self
                .view
                .state
                .version
                .checked_add(1)
                .ok_or(Rejection::Overflow)?;
        }
        Ok(self.change)
    }

    fn append(&mut self, turn: Turn, entry: Entry) -> Result<(), Rejection> {
        let seq = self
            .change
            .state
            .seq
            .checked_add(1)
            .ok_or(Rejection::Overflow)?;
        self.change.state.seq = seq;
        self.change.entries.push(Record {
            seq,
            turn,
            at_ms: self.env.now_ms,
            entry,
        });
        Ok(())
    }

    fn change_mode(&mut self, mode: EffectiveMode) -> Result<(), Rejection> {
        let spec = &self.view.head.spec;
        if !matches!(spec.kind, SessionKind::Chat) {
            return Err(Rejection::Denied);
        }
        if mode.runtime > spec.mode_ceiling.runtime
            || mode.interaction > spec.mode_ceiling.interaction
        {
            return Err(Rejection::NeedsBranch(mode));
        }
        if self.view.active().is_some() || !self.view.state.queue.is_empty() {
            return Err(Rejection::Busy);
        }
        self.change.state.mode = Some(mode);
        self.change.state.grants.clear();
        self.append(
            self.view.state.last_turn,
            Entry::Context {
                kind: ContextKind::ModeChanged,
                text: serde_json::to_string(&ModeChange {
                    epoch: spec.epoch,
                    mode,
                })
                .expect("typed effective mode"),
            },
        )
    }

    fn set_agent_option(
        &mut self,
        option: String,
        value: Option<AgentOptionValue>,
    ) -> Result<(), Rejection> {
        let spec = &self.view.head.spec;
        if !matches!(spec.kind, SessionKind::Chat) {
            return Err(Rejection::Denied);
        }
        if !matches!(spec.agent, AgentRef::External { .. })
            || !is_option_choice(&option, value.as_ref())
        {
            return Err(Rejection::InvalidInput);
        }
        let options = &mut self.change.state.agent_options;
        if let Some(value) = value {
            options.insert(option, value);
        } else {
            options.remove(&option);
        }
        Ok(())
    }

    fn turn(&mut self) -> Result<&mut TurnRecord, Rejection> {
        self.change
            .turn
            .as_mut()
            .filter(|t| !matches!(t.state, TurnState::Ended(_)))
            .ok_or(Rejection::NotRunning)
    }

    /// The tree has already settled in-flight calls in this same batch.
    fn recover(&mut self) -> Result<(), Rejection> {
        while let Some(input) = self.change.state.queue.front() {
            let receipt = input.receipt;
            self.withdraw(receipt)?;
            self.append(
                self.change.state.last_turn,
                Entry::WithdrawnOnRestart { receipt },
            )?;
        }
        if self.view.active().is_none() {
            return Ok(());
        }
        let turn = self.turn()?;
        turn.restarts = turn.restarts.saturating_add(1);
        let outcome = if turn.restarts > 5 {
            Outcome::Faulted("restart limit exceeded".into())
        } else {
            Outcome::Interrupted
        };
        self.finish(outcome, Usage::default())
    }

    fn stop(&mut self) -> Result<(), Rejection> {
        self.turn()?.state = TurnState::Stopping;
        Ok(())
    }

    fn observe(&mut self, obs: Observation) -> Result<(), Rejection> {
        let turn = self.turn()?;
        if turn.id != obs.turn {
            return Err(Rejection::Stale);
        }
        if turn.state == TurnState::Stopping
            && !matches!(
                obs.event,
                Event::Tool { .. }
                    | Event::ChildEnd { .. }
                    | Event::Finish(..)
                    | Event::ExternalEnd(..)
                    | Event::External(_)
            )
        {
            return Err(Rejection::NotRunning);
        }
        match obs.event {
            Event::Context(ContextKind::ModeChanged, _) => Err(Rejection::Denied),
            Event::Context(kind, text) => {
                self.ready()?;
                self.append(obs.turn, Entry::Context { kind, text })
            }
            Event::Draft(text) => {
                turn.draft = text;
                Ok(())
            }
            Event::Gate(ask) => self.open_gate(ask),
            Event::ReserveModel { metered } => self.reserve_model(metered),
            Event::Model { id, items, usage } => self.model(id, items, usage),
            Event::Intent(intent) => self.intent(intent),
            Event::ExternalPrompt {
                intent,
                input,
                visibility,
            } => self.external_prompt(intent, input, visibility),
            Event::External(update) => self.external_update(update),
            Event::ExternalEnd(result, usage) => self.external_end(result, usage),
            Event::Tool {
                call,
                attempt,
                completion,
            } => self.complete(call, attempt, completion),
            Event::Child { call, brief } => self.child(call, brief),
            Event::ChildEnd {
                call,
                session,
                outcome,
                summary,
                artifacts,
            } => self.child_end(call, session, outcome, summary, artifacts),
            Event::Maintenance(usage) => {
                if !turn.generating {
                    return Err(Rejection::Stale);
                }
                turn.generating = false;
                turn.budget.charge(usage.total_tokens);
                Ok(())
            }
            Event::Compact(proposal) => {
                self.ready()?;
                let entry = proposal
                    .checked(&self.view.head.spec, &self.view.window)
                    .ok_or(Rejection::InvalidCompaction)?;
                self.append(obs.turn, entry)
            }
            Event::Finish(outcome, usage) => self.finish(outcome, usage),
        }
    }

    fn ready(&self) -> Result<(), Rejection> {
        let turn = self.change.turn.as_ref().ok_or(Rejection::NotRunning)?;
        if turn.state != TurnState::Running
            || turn.generating
            || !turn.pending.is_empty()
            || self.waiting()
        {
            return Err(Rejection::Busy);
        }
        Ok(())
    }

    fn finish(&mut self, outcome: Outcome, usage: Usage) -> Result<(), Rejection> {
        let turn = self.turn()?;
        if turn.state == TurnState::Stopping && outcome == Outcome::Completed {
            return Err(Rejection::NotRunning);
        }
        if outcome == Outcome::Completed {
            self.ready()?;
        }
        self.close_unstarted()?;
        self.close_gates()?;
        let turn = self.turn()?;
        turn.state = TurnState::Ended(outcome.clone());
        turn.claims.clear();
        turn.generating = false;
        turn.draft.clear();
        let id = turn.id;
        self.append(id, Entry::TurnEnd { outcome, usage })
    }
}

#[cfg(test)]
mod tests;
