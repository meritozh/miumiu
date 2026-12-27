//! An approval is linked to a live worker. Only the committed verdict may
//! wake it. The worker requests a fresh dispatch through the same actor.
use super::*;
use miumiu_core::permission::{approval_expiry, builtin_gate, Gate};
use std::time::Duration;

pub(super) struct Approval {
    wake: oneshot::Sender<()>,
    expires: u64,
}

impl Tree {
    pub(super) async fn dispatch(
        &mut self,
        id: SessionId,
        turn: Turn,
        call: CallId,
    ) -> Result<Next> {
        let session = &self.sessions[&id];
        let dispatch = session.proposal(turn, call)?;
        if dispatch.effect.approval == miumiu_core::tool::ApprovalClass::Child {
            return self.open_child(id, dispatch).await;
        }
        let policy = &dispatch.intent.policy;
        let subject = policy.subject();
        let root = &self.sessions[&self.root].view.state;
        let consent = session.consent(call, subject)? || root.grants.contains(&subject);
        let mode = &session.head.spec().mode_ceiling;
        let gate = match builtin_gate(&dispatch.effect, mode, consent) {
            Gate::Allow if !consent && root.reapproval.contains(&subject) => Gate::Ask,
            gate => gate,
        };
        match gate {
            Gate::Refuse => Err(Rejection::Denied.into()),
            Gate::Allow => {
                self.sessions
                    .get_mut(&id)
                    .unwrap()
                    .permit(turn, dispatch)
                    .await
            }
            Gate::Ask => {
                let ask = Ask::Approval {
                    call,
                    description: format!("{} {}", policy.tool, dispatch.arguments),
                    subject: Some(subject),
                };
                self.sessions.get_mut(&id).unwrap().ask(turn, ask).await
            }
        }
    }

    pub(super) async fn resolve(
        &mut self,
        id: SessionId,
        gate: GateId,
        evidence: String,
        resolution: Resolution,
    ) -> Result<()> {
        let session = &self.sessions[&id];
        let mut batch = vec![session.decide(Command::Resolve(gate, evidence, resolution))?];
        if resolution == Resolution::Absent && self.root != id {
            if let Some(subject) = session.view.confirmation_subject(gate) {
                let root = self.session(self.root).await?;
                batch.push(root.decide(Command::RequireApproval(subject))?);
            }
        }
        self.commit(batch).await
    }

    pub(super) async fn answer(
        &mut self,
        id: SessionId,
        gate: GateId,
        revision: GateRevision,
        answer: Answer,
    ) -> Result<()> {
        let session = &self.sessions[&id];
        let live = session.approvals.get(&gate).ok_or(Rejection::StaleGate)?;
        if live.wake.is_closed() || self.drivers.clock.now_ms() >= live.expires {
            return Err(Rejection::StaleGate.into());
        }
        let grant = answer == Answer::AcceptForSession && id != self.root;
        let cancel = answer == Answer::Cancel;
        let verdict = session.decide(Command::Answer(gate, revision, answer))?;
        let mut batch = vec![verdict];
        if grant {
            let Ask::Approval {
                subject: Some(subject),
                ..
            } = session.view.gates[&gate].ask
            else {
                return Err(Rejection::InvalidAnswer.into());
            };
            batch.push(self.sessions[&self.root].decide(Command::Grant(subject))?);
        }
        self.commit(batch).await?;
        let session = self.sessions.get_mut(&id).unwrap();
        let approval = session.approvals.remove(&gate).unwrap();
        if cancel {
            session.tasks.token().cancel();
        }
        let _ = approval.wake.send(());
        Ok(())
    }

    pub(super) async fn commit(&mut self, batch: Vec<ChangeSet>) -> Result<()> {
        for change in self.writer.commit(batch).await? {
            self.sessions
                .get_mut(&change.session)
                .unwrap()
                .view
                .apply(change)?;
        }
        Ok(())
    }

    pub(super) async fn stop(&mut self, id: SessionId) -> Result<()> {
        let mut path = vec![id];
        while let Some(miumiu_core::decide::PendingCall::Child { session, .. }) = self.sessions
            [path.last().unwrap()]
        .view
        .active()
        .and_then(|t| t.pending.front())
        {
            path.push(*session);
        }
        let batch = path
            .iter()
            .rev()
            .map(|id| self.sessions[id].decide(Command::Stop))
            .collect::<Result<Vec<_>>>()?;
        self.commit(batch).await?;
        for id in path.into_iter().rev() {
            let session = self.sessions.get_mut(&id).unwrap();
            session.tasks.token().cancel();
            session.approvals.clear();
        }
        Ok(())
    }
}

impl Session {
    fn consent(&self, call: CallId, subject: Digest) -> Result<bool> {
        let gate = self
            .view
            .gates
            .values()
            .find(|g| matches!(g.ask, Ask::Approval {call: id, ..} if id == call));
        let Some(gate) = gate else { return Ok(false) };
        if !matches!(gate.ask, Ask::Approval {subject: Some(key), ..} if key == subject)
            || !matches!(gate.answer, Some(Answer::Accept | Answer::AcceptForSession))
        {
            return Err(Rejection::Denied.into());
        }
        Ok(true)
    }

    async fn ask(&mut self, turn: Turn, ask: Ask) -> Result<Next> {
        let now = self.drivers.clock.now_ms().min(i64::MAX as u64) as i64;
        let deadline = self
            .view
            .active()
            .and_then(|t| t.budget.deadline_ms)
            .and_then(|d| i64::try_from(d).ok());
        let expires = approval_expiry(now, deadline) as u64;
        let change = self.decide(Command::Observed(Observation {
            turn,
            event: Event::Gate(ask),
        }))?;
        let gate = *change.gates.keys().next().expect("approval gate");
        let mut batch = self.writer.commit(vec![change]).await?;
        self.view.apply(batch.pop().unwrap())?;
        let (wake, receiver) = oneshot::channel();
        self.approvals.insert(gate, Approval { wake, expires });
        self.expire(turn, Some(gate), expires);
        Ok(Next::Waiting(receiver))
    }

    pub(super) fn still_waiting(&self, turn: Turn, gate: Option<GateId>) -> bool {
        self.view
            .active()
            .is_some_and(|t| t.id == turn && t.state == TurnState::Running)
            && gate.is_none_or(|g| self.approvals.contains_key(&g))
    }

    pub(super) fn expire(&self, turn: Turn, gate: Option<GateId>, deadline: u64) {
        let delay = Duration::from_millis(deadline.saturating_sub(self.drivers.clock.now_ms()));
        let token = self.tasks.token();
        let mailbox = self.mailbox.clone();
        self.reader.supervisor.tasks.spawn(async move {
            tokio::select! {
                _ = token.cancelled() => {}
                _ = tokio::time::sleep(delay) => {
                    let _ = mailbox.tx.send((mailbox.id, Action::Expire(turn, gate))).await;
                }
            }
        });
    }
}
