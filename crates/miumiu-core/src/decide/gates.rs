use super::*;
use crate::permission::Gate;

impl ToolPolicy {
    pub fn subject(&self) -> Digest {
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, self).expect("typed tool policy");
        *hash.finalize().as_bytes()
    }
}

/// The effect target survives changes to arguments, policy and epoch.
/// A new finding of absence invalidates earlier consent for this target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reapproval {
    tool: String,
    claim: ResourceClaim,
    gate: GateId,
}

impl SessionState {
    fn grant(&mut self, subject: Digest) {
        self.grants.insert(subject);
    }

    pub(super) fn require_approval(&mut self, target: Reapproval) {
        self.reapproval
            .retain(|old| old.tool != target.tool || old.claim != target.claim);
        self.reapproval.push(target);
    }

    fn retry_subject(&self, intent: &Intent) -> Option<Digest> {
        let claim = intent.write_claim()?;
        let latest = self
            .reapproval
            .iter()
            .rev()
            .find(|target| target.tool == intent.policy.tool && target.claim.overlaps(claim))?;
        // The gate identity separates pre-resolution grants (including one
        // for a different spelling of the retry) from new, exact approvals.
        let mut hash = blake3::Hasher::new();
        hash.update(latest.gate.0.as_bytes());
        hash.update(&intent.policy.subject());
        Some(*hash.finalize().as_bytes())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Approval {
    Proceed,
    Ask {
        subject: Digest,
        reason: ApprovalReason,
    },
    Declined(Option<String>),
}

impl SessionView {
    fn confirmation_target(&self, id: GateId) -> Result<Reapproval, Rejection> {
        let gate = self.gates.get(&id).ok_or(Rejection::StaleGate)?;
        let Ask::ConfirmEffect { call, claim } = &gate.ask else {
            return Err(Rejection::InvalidAnswer);
        };
        self.window
            .iter()
            .rev()
            .find_map(|record| match &record.entry {
                Entry::Intent(intent) if record.turn == gate.turn && intent.call == *call => {
                    Some(Reapproval {
                        tool: intent.policy.tool.clone(),
                        claim: claim.clone(),
                        gate: id,
                    })
                }
                _ => None,
            })
            .ok_or(Rejection::CallMismatch)
    }

    fn belongs_to(&self, root: &SessionView) -> bool {
        match self.head.spec.kind {
            SessionKind::Child { parent, .. } => parent == root.head.spec.id,
            _ => self.head.spec.id == root.head.spec.id,
        }
    }

    /// Both proposal and final Intent must check the exact approval subject.
    pub fn approval(
        &self,
        root: &SessionView,
        intent: &Intent,
        policy: Gate,
    ) -> Result<Approval, Rejection> {
        if !self.belongs_to(root) || policy == Gate::Refuse {
            return Err(Rejection::Denied);
        }
        let retry = root.state.retry_subject(intent);
        let subject = retry.unwrap_or_else(|| intent.policy.subject());
        if let Some(gate) = self.gates.values().find(|gate| {
            gate.turn == self.state.last_turn
                && matches!(gate.ask, Ask::Approval {call, ..} if call == intent.call)
        }) {
            if !matches!(gate.ask, Ask::Approval {subject: Some(key), ..} if key == subject) {
                return Err(Rejection::Denied);
            }
            return match &gate.answer {
                Some(Answer::Accept | Answer::AcceptForSession) => Ok(Approval::Proceed),
                Some(Answer::DeclineWithReason(reason)) => {
                    Ok(Approval::Declined(Some(reason.clone())))
                }
                Some(Answer::Decline) => Ok(Approval::Declined(None)),
                _ => Err(Rejection::Denied),
            };
        }
        let needs_consent = retry.is_some() || policy == Gate::Ask;
        Ok(if needs_consent && !root.state.grants.contains(&subject) {
            Approval::Ask {
                subject,
                reason: if retry.is_some() {
                    ApprovalReason::Reapproval
                } else {
                    ApprovalReason::Policy
                },
            }
        } else {
            Approval::Proceed
        })
    }
}

/// An Owner answer plus every live approval its session grant covers.
/// Each session appears at most once; the answered session is first.
#[allow(clippy::too_many_arguments)]
pub fn answer_in_tree<'a>(
    view: &SessionView,
    root: &SessionView,
    gate: GateId,
    revision: GateRevision,
    answer: Answer,
    tree: impl IntoIterator<Item = &'a SessionView>,
    live: &BTreeSet<GateId>,
    env: &Supplied,
) -> Result<Vec<ChangeSet>, Rejection> {
    if !view.belongs_to(root) {
        return Err(Rejection::Denied);
    }
    let mut clicked = Decision::new(view, root, env);
    let grant = answer == Answer::AcceptForSession;
    clicked.answer(gate, revision, answer)?;
    if !grant {
        return Ok(vec![clicked.into_change()?]);
    }
    let Ask::Approval {
        subject: Some(subject),
        ..
    } = view.gates[&gate].ask
    else {
        return Err(Rejection::InvalidAnswer);
    };
    clicked.settle(subject, live)?;
    let mut batch = vec![clicked.into_change()?];
    let mut seen = BTreeSet::from([view.head.spec.id]);
    if seen.insert(root.head.spec.id) {
        let mut owner = Decision::new(root, root, env);
        owner.change.state.grant(subject);
        owner.settle(subject, live)?;
        batch.push(owner.into_change()?);
    }
    for other in tree {
        if !other.belongs_to(root) || !seen.insert(other.head.spec.id) {
            continue;
        }
        let mut decision = Decision::new(other, root, env);
        if decision.settle(subject, live)? > 0 {
            batch.push(decision.into_change()?);
        }
    }
    Ok(batch)
}

/// A child's verdict and the root's retry restriction must commit together.
/// A subsequent child consults that same root even after a restart.
pub fn resolve_effect(
    view: &SessionView,
    root: &SessionView,
    gate: GateId,
    evidence: String,
    resolution: Resolution,
    env: &Supplied,
) -> Result<Vec<ChangeSet>, Rejection> {
    let SessionKind::Child { parent, .. } = view.head.spec.kind else {
        return Ok(vec![decide(
            view,
            Command::Resolve(gate, evidence, resolution),
            env,
        )?]);
    };
    if parent != root.head.spec.id {
        return Err(Rejection::Denied);
    }
    let mut child = Decision::new(view, root, env);
    let retry = child.resolve(gate, evidence, resolution)?;
    let mut batch = vec![child.into_change()?];
    if let Some(target) = retry {
        let mut owner = Decision::new(root, root, env);
        owner.change.state.require_approval(target);
        batch.push(owner.into_change()?);
    }
    Ok(batch)
}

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
                    self.change.state.grant(*subject);
                }
            }
            (Ask::Approval { .. }, Answer::DeclineWithReason(reason))
                if !reason.trim().is_empty() => {}
            (Ask::Question { .. }, Answer::Text(text)) if !text.trim().is_empty() => {}
            (Ask::Question { .. } | Ask::Approval { .. }, Answer::Cancel) => self.stop()?,
            _ => return Err(Rejection::InvalidAnswer),
        }
        self.verdict(id, answer, Actor::Owner)
    }

    fn settle(&mut self, subject: Digest, live: &BTreeSet<GateId>) -> Result<usize, Rejection> {
        let Some(turn) = self.view.active().filter(|t| t.state == TurnState::Running) else {
            return Ok(0);
        };
        let mut count = 0;
        for (&id, gate) in &self.view.gates {
            if gate.turn != turn.id
                || gate.answer.is_some()
                || self.change.gates.contains_key(&id)
                || !live.contains(&id)
                || !matches!(gate.ask, Ask::Approval { subject: Some(s), .. } if s == subject)
            {
                continue;
            }
            self.verdict(id, Answer::Accept, Actor::Kernel)?;
            count += 1;
        }
        Ok(count)
    }

    pub(super) fn resolve(
        &mut self,
        id: GateId,
        evidence: String,
        resolution: Resolution,
    ) -> Result<Option<Reapproval>, Rejection> {
        if !matches!(self.open(id)?.ask, Ask::ConfirmEffect { .. }) || evidence.trim().is_empty() {
            return Err(Rejection::InvalidAnswer);
        }
        let target = (resolution == Resolution::Absent)
            .then(|| self.view.confirmation_target(id))
            .transpose()?;
        self.verdict(
            id,
            Answer::Resolved {
                evidence,
                resolution,
            },
            Actor::Owner,
        )?;
        Ok(target)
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
