//! One serialized decision point per tree. Only storage can hold up its
//! mailbox. A worker drives a turn through typed requests to that mailbox.
mod children;
mod control;
mod memory;
use super::compaction::{self, Generation};
use super::supervisor::SessionTasks;
use super::{
    builtin, external,
    ports::{AskedApproval, Verdict},
    store::Reader,
    Committer, Drivers, Error, Result,
};
use super::{history, PreviewDigest, PurgeReport};
use miumiu_core::{
    brief::Disclosure,
    decide::{
        decide, ChangeSet, Command, Event, Ids, Observation, Receipt, Rejection, SessionView,
        Submission, Supplied, TurnState, WhenBusy,
    },
    entry::{Answer, Ask, Entry, Intent, ModelItem, Outcome, Part, Resolution},
    permission::Asked,
    render::render,
    session::{
        AgentRef, CallId, GateId, GateRevision, ReceiptId, Seq, SessionHead, SessionId, Turn,
    },
    AgentOptionValue,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

type Media = BTreeMap<miumiu_core::session::BlobRef, Vec<u8>>;
type Reply<T> = oneshot::Sender<Result<T>>;

pub(super) enum Next {
    Recorded,
    Declined(Option<String>),
    Refused(&'static str),
    Invoke(builtin::Dispatch),
    Waiting(oneshot::Receiver<()>),
    Child(oneshot::Receiver<miumiu_core::entry::Usage>),
}

enum Action {
    Fork(Option<Seq>, Option<Box<super::OpenSession>>, Reply<SessionId>),
    Purge(Option<PreviewDigest>, Reply<PurgeReport>),
    ExpireSession(u64, Reply<()>),
    ChangeMode(Asked, Reply<()>),
    SetAgentOption(String, Option<AgentOptionValue>, Reply<()>),
    Stop(Reply<()>),
    Expire(Turn, Option<GateId>),
    Answer(GateId, GateRevision, Answer, Reply<()>),
    Submit(Submission, Media, Reply<Receipt>),
    Withdraw(ReceiptId, Reply<()>),
    Resolve(GateId, String, Resolution, Reply<()>),
    MemoryDelta(Turn, Reply<()>),
    Generate(Turn, bool, Reply<Generation>),
    Dispatch(Turn, CallId, Reply<Next>),
    Prepare(
        Turn,
        Intent,
        Disclosure,
        u64,
        Reply<Option<oneshot::Receiver<()>>>,
    ),
    Permission(Turn, AskedApproval, oneshot::Sender<Verdict>, Reply<()>),
    Observed(Observation, Reply<()>),
}

#[derive(Clone)]
pub(super) struct Mailbox {
    id: SessionId,
    tx: mpsc::Sender<(SessionId, Action)>,
}

impl Mailbox {
    async fn request<T>(&self, build: impl FnOnce(Reply<T>) -> Action) -> Result<T> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send((self.id, build(reply)))
            .await
            .map_err(|_| Error::Stopped)?;
        rx.await.map_err(|_| Error::Stopped)?
    }

    pub async fn fork(
        &self,
        at: Option<Seq>,
        open: Option<super::OpenSession>,
    ) -> Result<SessionId> {
        self.request(|reply| Action::Fork(at, open.map(Box::new), reply))
            .await
    }

    pub async fn expire_session(&self, version: u64) -> Result<()> {
        self.request(|reply| Action::ExpireSession(version, reply))
            .await
    }

    pub async fn purge(&self, confirm: Option<PreviewDigest>) -> Result<PurgeReport> {
        self.request(|reply| Action::Purge(confirm, reply)).await
    }

    pub async fn change_mode(&self, mode: Asked) -> Result<()> {
        self.request(|reply| Action::ChangeMode(mode, reply)).await
    }

    pub async fn set_agent_option(
        &self,
        option: String,
        value: Option<AgentOptionValue>,
    ) -> Result<()> {
        self.request(|reply| Action::SetAgentOption(option, value, reply))
            .await
    }

    pub async fn stop(&self) -> Result<()> {
        self.request(Action::Stop).await
    }

    pub async fn answer(&self, gate: GateId, revision: GateRevision, answer: Answer) -> Result<()> {
        self.request(|reply| Action::Answer(gate, revision, answer, reply))
            .await
    }

    pub async fn submit(&self, input: Submission, media: Media) -> Result<Receipt> {
        self.request(|reply| Action::Submit(input, media, reply))
            .await
    }

    pub async fn withdraw(&self, id: ReceiptId) -> Result<()> {
        self.request(|reply| Action::Withdraw(id, reply)).await
    }

    pub async fn resolve(
        &self,
        gate: GateId,
        evidence: String,
        resolution: Resolution,
    ) -> Result<()> {
        self.request(|reply| Action::Resolve(gate, evidence, resolution, reply))
            .await
    }

    pub async fn memory_delta(&self, turn: Turn) -> Result<()> {
        self.request(|reply| Action::MemoryDelta(turn, reply)).await
    }

    pub async fn generate(&self, turn: Turn, maintain: bool) -> Result<Generation> {
        self.request(|reply| Action::Generate(turn, maintain, reply))
            .await
    }

    pub async fn dispatch(&self, turn: Turn, call: CallId) -> Result<Next> {
        self.request(|reply| Action::Dispatch(turn, call, reply))
            .await
    }

    pub async fn prepare(
        &self,
        turn: Turn,
        intent: Intent,
        input: &Disclosure,
        visibility: u64,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        loop {
            let package = Disclosure {
                prompt: input.prompt.clone(),
                through: input.through,
            };
            let wait = self
                .request(|reply| Action::Prepare(turn, intent.clone(), package, visibility, reply))
                .await?;
            let Some(verdict) = wait else { return Ok(()) };
            tokio::select! {
                biased;
                _ = stop.cancelled() => return Err(Error::Stopped),
                response = verdict => response.map_err(|_| Error::Stopped)?,
            }
        }
    }

    pub async fn permission(
        &self,
        turn: Turn,
        ask: AskedApproval,
        answer: oneshot::Sender<Verdict>,
    ) -> Result<()> {
        self.request(|reply| Action::Permission(turn, ask, answer, reply))
            .await
    }

    pub async fn report(&self, turn: Turn, event: Event) -> Result<()> {
        self.request(|reply| Action::Observed(Observation { turn, event }, reply))
            .await
    }
}

#[derive(Default)]
pub(super) struct Trees {
    routes: Mutex<BTreeMap<SessionId, Mailbox>>,
}

impl Trees {
    pub async fn route(
        &self,
        id: SessionId,
        reader: &Reader,
        writer: &Committer,
        drivers: &Drivers,
    ) -> Result<Mailbox> {
        reader.supervisor.running()?;
        if let Some(route) = self.routes.lock().unwrap().get(&id) {
            return Ok(route.clone());
        }
        let root = reader
            .read(move |db| db.actor_root(id)?.ok_or(Error::NotFound))
            .await?;
        if writer.fenced.contains(&root) {
            return Err(Error::RecoveryBlocked(root));
        }
        let mut routes = self.routes.lock().unwrap();
        let tree = routes.entry(root).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(32);
            let tree = Tree {
                root,
                sessions: BTreeMap::new(),
                reader: reader.clone(),
                writer: writer.clone(),
                drivers: drivers.clone(),
                tx: tx.clone(),
            };
            reader.supervisor.tasks.spawn(tree.run(rx));
            Mailbox { id: root, tx }
        });
        let mailbox = Mailbox {
            id,
            tx: tree.tx.clone(),
        };
        routes.insert(id, mailbox.clone());
        Ok(mailbox)
    }
}

struct Tree {
    root: SessionId,
    sessions: BTreeMap<SessionId, Session>,
    reader: Reader,
    writer: Committer,
    drivers: Drivers,
    tx: mpsc::Sender<(SessionId, Action)>,
}

impl Tree {
    async fn run(mut self, mut rx: mpsc::Receiver<(SessionId, Action)>) {
        let stop = self.reader.supervisor.root.clone();
        // An unexpected actor exit must not leave live workers with no owner.
        let _guard = stop.clone().drop_guard();
        loop {
            let (id, action) = tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                msg = rx.recv() => match msg { Some(msg) => msg, None => break },
            };
            // A retired session has no live head to hydrate. Its metadata
            // still identifies the actor that serializes a later purge.
            if !matches!(action, Action::Purge(..) | Action::ExpireSession(..)) {
                if let Err(error) = self.session(id).await {
                    action.reject(error);
                    continue;
                }
            }
            match action {
                Action::Answer(gate, revision, answer, reply) => {
                    let _ = reply.send(self.answer(id, gate, revision, answer).await);
                }
                Action::Fork(at, open, reply) => {
                    let drivers = self.drivers.clone();
                    let batch = self
                        .reader
                        .read(move |db| {
                            let branch = history::fork(db, id, at, &drivers, open.map(|o| *o))?;
                            Ok((branch, db.visibility_epoch()?))
                        })
                        .await;
                    let result = match batch {
                        Ok(((fork, batch), visibility)) => self.writer
                            .commit_at(batch, Some(visibility)).await.map(|_| fork),
                        Err(error) => Err(error),
                    };
                    let _ = reply.send(result);
                }
                Action::ExpireSession(version, reply) => {
                    let result = self
                        .writer
                        .expire_session(id, version, self.drivers.clock.now_ms())
                        .await;
                    if result.is_ok() {
                        self.sessions.clear();
                    }
                    let _ = reply.send(result);
                }
                Action::Purge(confirm, reply) => {
                    let result = self.writer.purge(id, confirm).await;
                    if result.as_ref().is_ok_and(|report| report.purged) {
                        self.sessions.clear();
                    }
                    let _ = reply.send(result);
                }
                Action::ChangeMode(mode, reply) => {
                    let s = self.sessions.get_mut(&id).unwrap();
                    let _ = reply.send(s.change_mode(mode).await);
                }
                Action::SetAgentOption(option, value, reply) => {
                    let s = self.sessions.get_mut(&id).unwrap();
                    let _ = reply.send(
                        s.apply(Command::SetAgentOption { option, value })
                            .await
                            .map(drop),
                    );
                }
                Action::Stop(reply) => {
                    let _ = reply.send(self.stop(id).await);
                }
                Action::Expire(turn, gate) => {
                    if self.sessions[&id].still_waiting(turn, gate) {
                        if let Err(error) = self.stop(id).await {
                            tracing::error!(%error, "deadline stop failed");
                            stop.cancel();
                        }
                    }
                }
                Action::Submit(input, media, reply) => {
                    let s = self.sessions.get_mut(&id).unwrap();
                    let _ = reply.send(s.submit(input, media).await);
                }
                Action::Withdraw(receipt, reply) => {
                    let s = self.sessions.get_mut(&id).unwrap();
                    let _ = reply.send(s.apply(Command::Withdraw(receipt)).await.map(drop));
                }
                Action::Resolve(gate, evidence, resolution, reply) => {
                    let _ = reply.send(self.resolve(id, gate, evidence, resolution).await);
                }
                Action::MemoryDelta(turn, reply) => {
                    let session = self.sessions.get_mut(&id).unwrap();
                    let _ = reply.send(session.memory_delta(turn).await);
                }
                Action::Generate(turn, maintain, reply) => {
                    let s = self.sessions.get_mut(&id).unwrap();
                    let _ = reply.send(s.generate(turn, maintain).await);
                }
                Action::Dispatch(turn, call, reply) => {
                    let _ = reply.send(self.dispatch(id, turn, call).await);
                }
                Action::Prepare(turn, intent, input, visibility, reply) => {
                    let _ = reply.send(self.prepare(id, turn, intent, input, visibility).await);
                }
                Action::Permission(turn, ask, answer, reply) => {
                    let _ = reply.send(self.permission(id, turn, ask, answer).await);
                }
                Action::Observed(obs, reply) => {
                    let _ = reply.send(self.observe(id, obs).await);
                }
            }
        }
    }

    async fn session(&mut self, id: SessionId) -> Result<&mut Session> {
        let slot = self.sessions.entry(id);
        if let std::collections::btree_map::Entry::Occupied(s) = slot {
            return Ok(s.into_mut());
        }
        let (head, view) = self
            .reader
            .read(move |db| {
                let head = db.head(id)?.ok_or(Error::NotFound)?;
                let view = db.session(id)?.ok_or(Error::NotFound)?;
                Ok((head, view))
            })
            .await?;
        Ok(slot.or_insert(Session {
            head: Arc::new(head),
            view,
            mailbox: Mailbox {
                id,
                tx: self.tx.clone(),
            },
            writer: self.writer.clone(),
            reader: self.reader.clone(),
            drivers: self.drivers.clone(),
            joined: None,
            approvals: BTreeMap::new(),
            tasks: self.reader.supervisor.session(),
        }))
    }
}

impl Action {
    fn reject(self, error: Error) {
        match self {
            Self::Submit(.., tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Fork(.., tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Purge(_, tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Prepare(.., tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Expire(..) => {}
            Self::MemoryDelta(_, tx)
            | Self::Stop(tx)
            | Self::ExpireSession(_, tx)
            | Self::ChangeMode(_, tx)
            | Self::SetAgentOption(_, _, tx)
            | Self::Answer(_, _, _, tx)
            | Self::Resolve(_, _, _, tx)
            | Self::Withdraw(_, tx)
            | Self::Permission(_, _, _, tx)
            | Self::Observed(_, tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Generate(_, _, tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Dispatch(_, _, tx) => {
                let _ = tx.send(Err(error));
            }
        }
    }
}

struct Session {
    head: Arc<SessionHead>,
    view: SessionView,
    mailbox: Mailbox,
    writer: Committer,
    reader: Reader,
    drivers: Drivers,
    tasks: SessionTasks,
    approvals: BTreeMap<GateId, control::Approval>,
    joined: Option<oneshot::Sender<miumiu_core::entry::Usage>>,
}

impl Session {
    fn decide(&self, command: Command) -> Result<ChangeSet> {
        let env = Supplied {
            now_ms: self.drivers.clock.now_ms(),
            ids: Ids {
                gate: Some(GateId(Uuid::now_v7())),
                ..Ids::default()
            },
        };
        let mut change = decide(&self.view, command, &env)?;
        // A queue wait is not execution time. Bind the relative duration
        // only when an input starts a turn, never on replay or a steer.
        if change.state.last_turn > self.view.state.last_turn {
            let turn = change.turn.as_mut().ok_or(Rejection::Stale)?;
            let limits = &self.drivers.turn_limits;
            let cap = miumiu_core::budget::Budget {
                calls: limits.max_model_iterations.map(|n| n.get() as u64),
                tokens: limits.max_total_tokens.map(|n| n.get()),
                deadline_ms: limits.max_duration.map(|duration| {
                    env.now_ms
                        .saturating_add(duration.as_millis().try_into().unwrap_or(u64::MAX))
                }),
            };
            turn.budget = miumiu_core::budget::attenuate(&cap, &turn.budget);
        }
        Ok(change)
    }

    async fn change_mode(&mut self, patch: Asked) -> Result<()> {
        let spec = self.head.spec();
        let profile = match &spec.agent {
            AgentRef::Builtin { .. } => None,
            AgentRef::External { profile } => Some(profile.as_str()),
        };
        let current = self.view.mode();
        let asked = Asked {
            runtime: patch.runtime.or(Some(current.runtime)),
            interaction: patch.interaction.or(Some(current.interaction)),
        };
        let mode = self.drivers.modes.resolve(profile, &spec.features, asked)?;
        self.apply(Command::ChangeMode(mode)).await.map(drop)
    }

    async fn apply(&mut self, command: Command) -> Result<Option<Receipt>> {
        self.publish(self.decide(command)?).await
    }

    async fn publish(&mut self, change: ChangeSet) -> Result<Option<Receipt>> {
        if let Some(receipt) = change.replay {
            return Ok(Some(receipt));
        }
        let receipt = change.receipts.values().next().copied();
        let guard = self.visibility_guard(&change);
        let mut batch = self.writer.commit_at(vec![change], guard).await?;
        self.view
            .apply(batch.pop().expect("single session commit"))?;
        Ok(receipt)
    }

    // Publication and grants are checked at the writer, where they cannot
    // race a purge. Loss, cancellation and audit records must still settle.
    fn visibility_guard(&self, change: &ChangeSet) -> Option<mmdb::CommitCursor> {
        if !matches!(self.head.spec().agent, AgentRef::External { .. }) {
            return None;
        }
        if let Some(Entry::ExternalPrompt { visibility, .. }) =
            change.entries.last().map(|r| &r.entry)
        {
            return Some(mmdb::CommitCursor(*visibility));
        }
        if !change.entries.iter().any(|r| {
            matches!(
                r.entry,
                Entry::Model { .. }
                    | Entry::Gate {
                        ask: Ask::Approval { .. },
                        ..
                    }
                    | Entry::Verdict {
                        answer: Answer::Accept | Answer::AcceptForSession,
                        ..
                    }
            )
        }) {
            return None;
        }
        self.disclosure_epoch()
    }

    fn disclosure_epoch(&self) -> Option<mmdb::CommitCursor> {
        self.view
            .window
            .iter()
            .rev()
            .take_while(|r| r.turn == self.view.state.last_turn)
            .find_map(|r| match r.entry {
                Entry::ExternalPrompt { visibility, .. } => Some(mmdb::CommitCursor(visibility)),
                _ => None,
            })
    }

    async fn submit(&mut self, input: Submission, media: Media) -> Result<Receipt> {
        if matches!(
            self.head.spec().kind,
            miumiu_core::session::SessionKind::Child { .. }
        ) {
            return Err(Rejection::Denied.into());
        }
        let previous = self.view.state.last_turn;
        let replay = self.view.receipts.contains_key(&input.receipt);
        if !replay {
            if let AgentRef::External { profile } = &self.head.spec().agent {
                if !self.drivers.external.contains_key(profile)
                    || input.author != miumiu_core::entry::Author::Owner
                    || input.budget.tokens.is_some()
                    || !Drivers::permits_external(&self.drivers.turn_limits)
                {
                    return Err(Rejection::Denied.into());
                }
            }
            let required = input
                .parts
                .iter()
                .filter_map(|part| match part {
                    Part::Media { blob, .. } => Some(*blob),
                    Part::Text(_) => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            if required.iter().ne(media.keys())
                || (!media.is_empty()
                    && matches!(self.head.spec().agent, AgentRef::External { .. }))
                || media.iter().any(|(key, bytes)| {
                    bytes.is_empty() || miumiu_core::session::BlobRef::of(bytes) != *key
                })
            {
                return Err(Rejection::InvalidInput.into());
            }
        }
        let mut change = self.decide(Command::Submit(input))?;
        change.blobs.extend(media);
        let receipt = self
            .publish(change)
            .await?
            .expect("submit returns a receipt");
        if previous != self.view.state.last_turn {
            self.start();
        }
        Ok(receipt)
    }

    fn start(&mut self) {
        let turn = self.view.active().expect("committed turn");
        let stop = self.tasks.begin_turn();
        if let Some(deadline) = turn.budget.deadline_ms {
            self.expire(turn.id, None, deadline);
        }
        if let AgentRef::External { profile } = &self.head.spec().agent {
            let worker = external::Worker::new(
                &self.view,
                self.drivers.external[profile].clone(),
                self.mailbox.clone(),
                self.writer.visibility.clone(),
                stop,
                self.drivers.clock.clone(),
                self.reader.supervisor.root.clone(),
            );
            self.reader.supervisor.tasks.spawn(worker.run());
            return;
        }
        let worker = builtin::Worker {
            session: self.view.effective_spec(),
            turn: turn.id,
            head: self.head.clone(),
            visibility: self.writer.visibility.clone(),
            mailbox: self.mailbox.clone(),
            drivers: self.drivers.clone(),
            reader: self.reader.clone(),
            stop,
        };
        self.reader.supervisor.tasks.spawn(worker.run());
    }

    fn reconcile_stop(&self, obs: &mut Observation) {
        if let Event::Finish(outcome, _) = &mut obs.event {
            if self
                .view
                .active()
                .is_some_and(|t| t.state == TurnState::Stopping)
            {
                *outcome = Outcome::Cancelled;
            }
        }
    }

    async fn observed(&mut self, mut obs: Observation) -> Result<()> {
        self.reconcile_stop(&mut obs);
        let finished = matches!(obs.event, Event::Finish(..) | Event::ExternalEnd(..));
        let checkpoint = matches!(obs.event, Event::Compact(_));
        self.apply(Command::Observed(obs)).await?;
        if checkpoint {
            let expected = self
                .view
                .window
                .last()
                .expect("committed checkpoint")
                .clone();
            let id = self.head.spec().id;
            self.reader
                .read(move |db| {
                    if db.records(id, expected.seq - 1).next().transpose()? != Some(expected) {
                        return Err(
                            mmdb::StoreError::Corrupt("checkpoint readback mismatch").into()
                        );
                    }
                    Ok(())
                })
                .await?;
        }
        if !finished {
            return Ok(());
        }
        self.approvals.clear();
        self.tasks.end_turn();
        if !self.view.state.queue.is_empty() {
            self.apply(Command::Consume).await?;
            self.start();
        }
        Ok(())
    }

    async fn generate(&mut self, turn: Turn, maintain: bool) -> Result<Generation> {
        if self.view.active().map(|t| t.id) != Some(turn) {
            return Err(Rejection::Stale.into());
        }
        let input_tokens = (self.drivers.input_tokens)(&self.head.spec().model)?;
        while self
            .view
            .state
            .queue
            .iter()
            .any(|s| s.when_busy == WhenBusy::Steer)
        {
            self.apply(Command::Consume).await?;
        }
        self.observed(Observation {
            turn,
            event: Event::ReserveModel { metered: true },
        })
        .await?;
        if self.head.record().owner_card.is_some() && self.writer.visibility.borrow_and_update().has_changed() {
            let id = self.head.spec().id;
            let head = self.reader.read(move |db| db.head(id)?.ok_or(Error::NotFound)).await?;
            self.view.head = head.record().clone();
            self.head = Arc::new(head);
        }
        let plan = render(&self.head, &self.view.window);
        let remaining = self.view.active().ok_or(Rejection::NotRunning)?.budget;
        compaction::prepare(
            plan,
            &self.view,
            input_tokens,
            maintain && remaining.calls != Some(0),
        )
    }

    fn proposal(&self, turn: Turn, call: CallId, root_profile: &str) -> Result<builtin::Dispatch> {
        let active = self
            .view
            .active()
            .filter(|t| t.id == turn)
            .ok_or(Rejection::Stale)?;
        if active.state != TurnState::Running {
            return Err(Error::Stopped);
        }
        if active.budget.tokens == Some(0)
            || active
                .budget
                .deadline_ms
                .is_some_and(|end| end <= self.drivers.clock.now_ms())
        {
            return Err(Rejection::Exhausted.into());
        }
        let items = self
            .view
            .window
            .iter()
            .rev()
            .find_map(|record| match &record.entry {
                Entry::Model { items, .. } if record.turn == turn => Some(items),
                _ => None,
            })
            .ok_or(Rejection::CallMismatch)?;
        let (tool, args) = items
            .iter()
            .find_map(|item| match item {
                ModelItem::ToolCall {
                    call: id,
                    name,
                    arguments,
                    ..
                } if *id == call => Some((name, arguments)),
                _ => None,
            })
            .ok_or(Rejection::CallMismatch)?;
        let spec = self.view.effective_spec();
        let offer = builtin::offer(&self.head, &spec, &self.drivers, tool)?;
        Ok(builtin::Dispatch {
            effect: offer.effect,
            intent: builtin::authorize(&spec, root_profile, offer, call, tool, args)?,
            arguments: args.clone(),
            deadline: active.budget.deadline_ms,
        })
    }

    async fn permit(&mut self, turn: Turn, dispatch: builtin::Dispatch) -> Result<Next> {
        let call = dispatch.intent.call;
        // The commit made this exact attempt in-flight. Dispatch still
        // requires a live gate, reservation and claim at the I/O boundary.
        if let Err(error) = dispatch.check(&self.view, &self.drivers) {
            self.observed(Observation {
                turn,
                event: Event::Tool {
                    call,
                    attempt: dispatch.intent.attempt,
                    completion: miumiu_core::decide::Completion::Interrupted,
                },
            })
            .await?;
            return Err(error);
        }
        Ok(Next::Invoke(dispatch))
    }
}
