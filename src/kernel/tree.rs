//! One serialized decision point per tree. Only storage can hold up its
//! mailbox. A worker drives a turn through typed requests to that mailbox.
use super::supervisor::SessionTasks;
use super::{builtin, store::Reader, Committer, Drivers, Error, Result};
use miumiu_core::{
    decide::{
        decide, Command, Event, Ids, Observation, Receipt, Rejection, SessionView, Submission,
        Supplied, WhenBusy,
    },
    entry::{Entry, ModelItem, Part, Resolution},
    render::{render, RequestPlan},
    session::{AgentRef, CallId, GateId, ReceiptId, SessionHead, SessionId, Turn},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

type Reply<T> = oneshot::Sender<Result<T>>;

enum Action {
    Submit(Submission, Reply<Receipt>),
    Withdraw(ReceiptId, Reply<()>),
    Resolve(GateId, String, Resolution, Reply<()>),
    Generate(Turn, Reply<RequestPlan>),
    Dispatch(Turn, CallId, Reply<builtin::Dispatch>),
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

    pub async fn submit(&self, input: Submission) -> Result<Receipt> {
        self.request(|reply| Action::Submit(input, reply)).await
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

    pub async fn generate(&self, turn: Turn) -> Result<RequestPlan> {
        self.request(|reply| Action::Generate(turn, reply)).await
    }

    pub async fn dispatch(&self, turn: Turn, call: CallId) -> Result<builtin::Dispatch> {
        self.request(|reply| Action::Dispatch(turn, call, reply))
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
        let mut routes = self.routes.lock().unwrap();
        let tree = routes.entry(root).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(32);
            let tree = Tree {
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
            let session = self.session(id).await;
            match (session, action) {
                (Ok(s), Action::Submit(input, reply)) => {
                    let _ = reply.send(s.submit(input).await);
                }
                (Ok(s), Action::Withdraw(id, reply)) => {
                    let _ = reply.send(s.apply(Command::Withdraw(id)).await.map(drop));
                }
                (Ok(s), Action::Resolve(gate, evidence, resolution, reply)) => {
                    let _ = reply.send(
                        s.apply(Command::Resolve(gate, evidence, resolution))
                            .await
                            .map(drop),
                    );
                }
                (Ok(s), Action::Generate(turn, reply)) => {
                    let _ = reply.send(s.generate(turn).await);
                }
                (Ok(s), Action::Dispatch(turn, call, reply)) => {
                    let _ = reply.send(s.dispatch(turn, call).await);
                }
                (Ok(s), Action::Observed(obs, reply)) => {
                    let _ = reply.send(s.observed(obs).await);
                }
                (Err(error), action) => action.reject(error),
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
            tasks: self.reader.supervisor.session(),
        }))
    }
}

impl Action {
    fn reject(self, error: Error) {
        match self {
            Self::Submit(_, tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Resolve(_, _, _, tx) | Self::Withdraw(_, tx) | Self::Observed(_, tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Generate(_, tx) => {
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
}

impl Session {
    async fn apply(&mut self, command: Command) -> Result<Option<Receipt>> {
        let env = Supplied {
            now_ms: self.drivers.clock.now_ms(),
            ids: Ids {
                gate: Some(GateId(Uuid::now_v7())),
                ..Ids::default()
            },
        };
        let change = decide(&self.view, command, &env)?;
        if let Some(receipt) = change.replay {
            return Ok(Some(receipt));
        }
        let receipt = change.receipts.values().next().copied();
        let mut batch = self.writer.commit(vec![change]).await?;
        self.view
            .apply(batch.pop().expect("single session commit"))?;
        Ok(receipt)
    }

    async fn submit(&mut self, input: Submission) -> Result<Receipt> {
        let previous = self.view.state.last_turn;
        let replay = self.view.receipts.contains_key(&input.receipt);
        if !replay {
            if !matches!(self.head.spec().agent, AgentRef::Builtin { .. }) {
                return Err(Rejection::Denied.into());
            }
            // Raw blob handles are not an upload or authorization to read
            // unrelated content. Media ingress belongs at the host boundary.
            if input.parts.iter().any(|p| matches!(p, Part::Media { .. })) {
                return Err(Rejection::InvalidInput.into());
            }
        }
        let receipt = self
            .apply(Command::Submit(input))
            .await?
            .expect("submit returns a receipt");
        if previous != self.view.state.last_turn {
            self.start();
        }
        Ok(receipt)
    }

    fn start(&mut self) {
        let turn = self.view.active().expect("committed turn");
        let worker = builtin::Worker {
            turn: turn.id,
            head: self.head.clone(),
            mailbox: self.mailbox.clone(),
            drivers: self.drivers.clone(),
            reader: self.reader.clone(),
            stop: self.tasks.begin_turn(),
        };
        self.reader.supervisor.tasks.spawn(worker.run());
    }

    async fn observed(&mut self, obs: Observation) -> Result<()> {
        let finished = matches!(obs.event, Event::Finish(..));
        self.apply(Command::Observed(obs)).await?;
        if !finished {
            return Ok(());
        }
        self.tasks.end_turn();
        if !self.view.state.queue.is_empty() {
            self.apply(Command::Consume).await?;
            self.start();
        }
        Ok(())
    }

    async fn generate(&mut self, turn: Turn) -> Result<RequestPlan> {
        if self.view.active().map(|t| t.id) != Some(turn) {
            return Err(Rejection::Stale.into());
        }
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
        Ok(render(&self.head, &self.view.window))
    }

    async fn dispatch(&mut self, turn: Turn, call: CallId) -> Result<builtin::Dispatch> {
        let active = self
            .view
            .active()
            .filter(|t| t.id == turn)
            .ok_or(Rejection::Stale)?;
        if active.budget.tokens == Some(0) {
            return Err(Rejection::Exhausted.into());
        }
        let step = active.step;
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
        let intent = builtin::authorize(&self.head, &self.drivers, call, tool, args)?;
        let dispatch = builtin::Dispatch {
            intent: intent.clone(),
            arguments: args.clone(),
            step,
            deadline: active.budget.deadline_ms,
        };
        self.observed(Observation {
            turn,
            event: Event::Intent(intent),
        })
        .await?;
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
        Ok(dispatch)
    }
}
