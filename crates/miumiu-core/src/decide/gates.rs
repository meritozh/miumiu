use super::*;

impl Decision<'_> {
    pub(super) fn waiting(&self) -> bool {
        self.view
            .gates
            .values()
            .any(|g| g.answer.is_none() && !matches!(g.ask, Ask::ConfirmEffect { .. }))
    }

    pub(super) fn open_gate(&mut self, ask: Ask) -> Result<(), Rejection> {
        let gate = self.env.ids.gate.ok_or(Rejection::MissingId)?;
        if self.view.gates.contains_key(&gate) {
            return Err(Rejection::MissingId);
        }
        let turn = self.turn()?.id;
        self.change.gates.insert(
            gate,
            GateRecord {
                turn,
                revision: 1,
                ask: ask.clone(),
                answer: None,
            },
        );
        self.append(turn, Entry::Gate { gate, ask })
    }

    pub(super) fn answer(
        &mut self,
        id: GateId,
        revision: GateRevision,
        answer: Answer,
    ) -> Result<(), Rejection> {
        let gate = self.open(id)?;
        if gate.revision != revision
            || !self
                .view
                .active()
                .is_some_and(|t| t.id == gate.turn && t.state == TurnState::Running)
        {
            return Err(Rejection::StaleGate);
        }
        match (&gate.ask, &answer) {
            (Ask::Approval { .. }, Answer::Accept | Answer::Decline) => {}
            (
                Ask::Approval {
                    subject: Some(subject),
                    ..
                },
                Answer::AcceptForSession,
            ) => {
                if !matches!(self.view.head.spec.kind, SessionKind::Child { .. }) {
                    self.change.state.grants.insert(*subject);
                }
            }
            (Ask::Question { .. }, Answer::Text(text)) if !text.trim().is_empty() => {}
            (Ask::Question { .. } | Ask::Approval { .. }, Answer::Cancel) => self.stop()?,
            _ => return Err(Rejection::InvalidAnswer),
        }
        self.verdict(id, answer, Actor::Owner)
    }

    pub(super) fn resolve(
        &mut self,
        id: GateId,
        evidence: String,
        resolution: Resolution,
    ) -> Result<(), Rejection> {
        if !matches!(self.open(id)?.ask, Ask::ConfirmEffect { .. }) || evidence.trim().is_empty() {
            return Err(Rejection::InvalidAnswer);
        }
        self.verdict(
            id,
            Answer::Resolved {
                evidence,
                resolution,
            },
            Actor::Owner,
        )
    }

    pub(super) fn close_gates(&mut self) -> Result<(), Rejection> {
        for (&id, gate) in &self.view.gates {
            if gate.answer.is_none() && !matches!(gate.ask, Ask::ConfirmEffect { .. }) {
                self.verdict(id, Answer::Interrupted, Actor::Kernel)?;
            }
        }
        Ok(())
    }

    fn open(&self, id: GateId) -> Result<&GateRecord, Rejection> {
        self.view
            .gates
            .get(&id)
            .filter(|g| g.answer.is_none())
            .ok_or(Rejection::StaleGate)
    }

    fn verdict(&mut self, gate: GateId, answer: Answer, by: Actor) -> Result<(), Rejection> {
        let mut updated = self.open(gate)?.clone();
        updated.revision = updated.revision.checked_add(1).ok_or(Rejection::Overflow)?;
        updated.answer = Some(answer.clone());
        let turn = updated.turn;
        self.change.gates.insert(gate, updated);
        self.append(turn, Entry::Verdict { gate, answer, by })
    }
}
