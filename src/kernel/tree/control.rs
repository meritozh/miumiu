//! An approval is linked to a live worker. Only the committed verdict may
//! wake it. The worker requests a fresh dispatch through the same actor.
use super::*;
use miumiu_core::decide::Approval as Decision;
use miumiu_core::entry::{ApprovalBody, ApprovalRequest};
use miumiu_core::permission::{approval_expiry, builtin_gate, Gate, RequestKind};
use std::collections::BTreeSet;
use std::time::Duration;

pub(super) struct Approval {
    wake: Responder,
    expires: u64,
}

enum Responder {
    Builtin(oneshot::Sender<()>),
    External(oneshot::Sender<Verdict>),
}

impl Responder {
    fn is_closed(&self) -> bool {
        match self {
            Self::Builtin(tx) => tx.is_closed(),
            Self::External(tx) => tx.is_closed(),
        }
    }

    fn deliver(self, verdict: Verdict) {
        match self {
            Self::Builtin(tx) => {
                let _ = tx.send(());
            }
            Self::External(tx) => {
                let _ = tx.send(verdict);
            }
        }
    }
}

impl Tree {
    pub(super) async fn permission(
        &mut self,
        id: SessionId,
        turn: Turn,
        ask: AskedApproval,
        answer: oneshot::Sender<Verdict>,
    ) -> Result<()> {
        let session = &self.sessions[&id];
        let active = session
            .view
            .active()
            .filter(|t| t.id == turn && t.state == TurnState::Running)
            .ok_or(Rejection::StaleGate)?;
        let Some(miumiu_core::decide::PendingCall::InFlight(intent)) = active.pending.front()
        else {
            return Err(Rejection::CallMismatch.into());
        };
        if answer.is_closed() || session.tasks.token().is_cancelled() {
            return Err(Rejection::StaleGate.into());
        }
        let subject = ask
            .subject
            .as_deref()
            .map(|value| *blake3::keyed_hash(&intent.policy.boundary, value.as_bytes()).as_bytes());
        if subject.is_some_and(|key| self.sessions[&self.root].view.state.grants.contains(&key)) {
            let event = Event::External(miumiu_core::entry::ExternalUpdate::Decided {
                id: ask.id,
                description: ask.description,
                allowed: true,
            });
            let change = session.decide(Command::Observed(Observation { turn, event }))?;
            let epoch = session.disclosure_epoch().ok_or(Rejection::Stale)?;
            let mut batch = self.writer.commit_at(vec![change], Some(epoch)).await?;
            self.sessions
                .get_mut(&id)
                .unwrap()
                .view
                .apply(batch.pop().unwrap())?;
            let _ = answer.send(Verdict::Allow);
            return Ok(());
        }
        let gate = Ask::Approval {
            call: intent.call,
            description: ask.description,
            subject,
            request: Some(ask.request),
        };
        self.sessions
            .get_mut(&id)
            .unwrap()
            .wait_for(turn, gate, Responder::External(answer))
            .await
    }

    pub(super) async fn dispatch(
        &mut self,
        id: SessionId,
        turn: Turn,
        call: CallId,
    ) -> Result<Next> {
        let session = &self.sessions[&id];
        let root = &self.sessions[&self.root];
        let dispatch = session.proposal(turn, call, &root.head.spec().features.digest)?;
        if dispatch.intent.policy.execution == miumiu_core::entry::Execution::Memory {
            return self.dispatch_memory(id, turn, dispatch).await;
        }
        if dispatch.effect.approval == miumiu_core::tool::ApprovalClass::Child {
            return self.open_child(id, dispatch).await;
        }
        let mode = &session.view.mode();
        let policy = builtin_gate(&dispatch.effect, mode, false);
        match session
            .view
            .approval(&root.view, &dispatch.intent, policy)?
        {
            Decision::Proceed => {}
            Decision::Declined(reason) => return Ok(Next::Declined(reason)),
            Decision::Ask { subject, reason } => {
                let policy = &dispatch.intent.policy;
                let arguments = dispatch.arguments.to_string();
                let ask = Ask::Approval {
                    call,
                    description: format!("{} {}", policy.tool, arguments),
                    request: Some(ApprovalRequest {
                        kind: RequestKind::of_builtin(policy.execution, dispatch.effect.approval),
                        action: policy.tool.clone(),
                        body: Some(ApprovalBody::input(arguments)),
                        paths: Vec::new(),
                        reason,
                    }),
                    subject: Some(subject),
                };
                let wake = self.sessions.get_mut(&id).unwrap().ask(turn, ask).await?;
                return Ok(Next::Waiting(wake));
            }
        }
        self.commit_dispatch(id, turn, Event::Intent(dispatch.intent.clone()))
            .await?;
        self.sessions
            .get_mut(&id)
            .unwrap()
            .permit(turn, dispatch)
            .await
    }

    pub(super) async fn prepare(
        &mut self,
        id: SessionId,
        turn: Turn,
        intent: Intent,
        input: Disclosure,
        visibility: u64,
    ) -> Result<Option<oneshot::Receiver<()>>> {
        let session = &self.sessions[&id];
        let root = &self.sessions[&self.root];
        match session.view.approval(&root.view, &intent, Gate::Allow)? {
            Decision::Proceed => {}
            Decision::Declined(_) => return Err(Rejection::Denied.into()),
            Decision::Ask { subject, reason } => {
                let ask = Ask::Approval {
                    call: intent.call,
                    description: format!("{} {}", intent.policy.tool, input.prompt),
                    request: Some(ApprovalRequest {
                        kind: RequestKind::Permission,
                        action: intent.policy.tool,
                        body: Some(ApprovalBody::input(input.prompt)),
                        paths: Vec::new(),
                        reason,
                    }),
                    subject: Some(subject),
                };
                return self
                    .sessions
                    .get_mut(&id)
                    .unwrap()
                    .ask(turn, ask)
                    .await
                    .map(Some);
            }
        }
        self.commit_dispatch(
            id,
            turn,
            Event::ExternalPrompt {
                intent,
                input,
                visibility,
            },
        )
        .await?;
        Ok(None)
    }

    pub(super) async fn commit_dispatch(
        &mut self,
        id: SessionId,
        turn: Turn,
        event: Event,
    ) -> Result<()> {
        let change = miumiu_core::decide::decide_in_tree(
            &self.sessions[&id].view,
            &self.sessions[&self.root].view,
            Command::Observed(Observation { turn, event }),
            &Supplied {
                now_ms: self.drivers.clock.now_ms(),
                ids: Ids::default(),
            },
        )?;
        self.commit(vec![change]).await
    }

    pub(super) async fn resolve(
        &mut self,
        id: SessionId,
        gate: GateId,
        evidence: String,
        resolution: Resolution,
    ) -> Result<()> {
        self.session(self.root).await?;
        let batch = miumiu_core::decide::resolve_effect(
            &self.sessions[&id].view,
            &self.sessions[&self.root].view,
            gate,
            evidence,
            resolution,
            &Supplied {
                now_ms: self.drivers.clock.now_ms(),
                ids: Ids::default(),
            },
        )?;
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
        let now_ms = self.drivers.clock.now_ms();
        if live.wake.is_closed() || now_ms >= live.expires {
            return Err(Rejection::StaleGate.into());
        }
        let response = match answer {
            Answer::Accept | Answer::AcceptForSession => Verdict::Allow,
            Answer::Cancel => Verdict::Cancel,
            Answer::Decline | Answer::DeclineWithReason(_) => Verdict::Reject,
            Answer::Text(_) | Answer::Interrupted | Answer::Resolved { .. } => Verdict::Reject,
        };
        let cancel = answer == Answer::Cancel;
        let mut live = BTreeSet::new();
        if answer == Answer::AcceptForSession {
            for (&sid, candidate) in &self.sessions {
                // Only the clicked session has a disclosure guard on this commit.
                if candidate.tasks.token().is_cancelled()
                    || (sid != id
                        && matches!(candidate.view.head.spec.agent, AgentRef::External { .. }))
                {
                    continue;
                }
                for (&gid, entry) in &candidate.approvals {
                    if !entry.wake.is_closed() && now_ms < entry.expires {
                        live.insert(gid);
                    }
                }
            }
        }
        let batch = miumiu_core::decide::answer_in_tree(
            &session.view,
            &self.sessions[&self.root].view,
            gate,
            revision,
            answer,
            self.sessions.values().map(|s| &s.view),
            &live,
            &Supplied {
                now_ms,
                ids: Ids::default(),
            },
        )?;
        let mut woken = Vec::new();
        for change in &batch {
            for &gid in change.gates.keys() {
                woken.push((change.session, gid));
            }
        }
        self.commit(batch).await?;
        let session = self.sessions.get_mut(&id).unwrap();
        let approval = session.approvals.remove(&gate).unwrap();
        if cancel {
            session.tasks.token().cancel();
        }
        approval.wake.deliver(response);
        for (sid, gid) in woken {
            if (sid, gid) == (id, gate) {
                continue;
            }
            let session = self.sessions.get_mut(&sid).unwrap();
            let approval = session.approvals.remove(&gid).unwrap();
            approval.wake.deliver(Verdict::Allow);
        }
        Ok(())
    }

    pub(super) async fn commit(&mut self, batch: Vec<ChangeSet>) -> Result<()> {
        let guard = self.sessions[&batch[0].session].visibility_guard(&batch[0]);
        for change in self.writer.commit_at(batch, guard).await? {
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
    async fn ask(&mut self, turn: Turn, ask: Ask) -> Result<oneshot::Receiver<()>> {
        let (wake, receiver) = oneshot::channel();
        self.wait_for(turn, ask, Responder::Builtin(wake)).await?;
        Ok(receiver)
    }

    async fn wait_for(&mut self, turn: Turn, ask: Ask, wake: Responder) -> Result<()> {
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
        let guard = self.visibility_guard(&change);
        let mut batch = self.writer.commit_at(vec![change], guard).await?;
        self.view.apply(batch.pop().unwrap())?;
        self.approvals.insert(gate, Approval { wake, expires });
        self.expire(turn, Some(gate), expires);
        Ok(())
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
