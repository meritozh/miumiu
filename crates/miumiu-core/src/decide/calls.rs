use super::*;
use crate::{brief::MAX_BYTES, EffectClass};

/// Bind a proposal to the exact argument body independently of object order.
pub fn args_digest(arguments: &serde_json::Value) -> Digest {
    let mut canonical = arguments.clone();
    canonical.sort_all_objects();
    let mut hash = blake3::Hasher::new();
    serde_json::to_writer(&mut hash, &canonical).expect("JSON values can be encoded");
    *hash.finalize().as_bytes()
}

impl Decision<'_> {
    pub(super) fn reserve_model(&mut self, metered: bool) -> Result<(), Rejection> {
        self.ready()?;
        let now = self.env.now_ms;
        let turn = self.turn()?;
        turn.budget = turn
            .budget
            .reserve(now, metered)
            .ok_or(Rejection::Exhausted)?;
        turn.generating = true;
        let id = turn.id;
        let closing = self
            .view
            .active()
            .and_then(|t| t.budget.calls)
            .is_some_and(|n| n <= 2);
        if closing
            && !self
                .view
                .window
                .iter()
                .rev()
                .take_while(|r| r.turn == id)
                .any(|r| {
                    matches!(
                        r.entry,
                        Entry::Context {
                            kind: ContextKind::BudgetNotice,
                            ..
                        }
                    )
                })
        {
            self.append(id, Entry::Context {
                kind: ContextKind::BudgetNotice,
                text: "At most two model calls remain, including this one. Finish with the available evidence.".into(),
            })?;
        }
        Ok(())
    }

    pub(super) fn model(
        &mut self,
        id: Option<String>,
        items: Vec<ModelItem>,
        usage: Usage,
    ) -> Result<(), Rejection> {
        let turn = self.turn()?;
        if !turn.generating {
            return Err(Rejection::Stale);
        }
        let mut calls = BTreeSet::new();
        for item in &items {
            let ModelItem::ToolCall {
                call,
                name,
                arguments,
                ..
            } = item
            else {
                continue;
            };
            if !calls.insert(*call) {
                return Err(Rejection::CallMismatch);
            }
            turn.pending.push_back(PendingCall::Proposed {
                call: *call,
                tool: name.clone(),
                args_digest: args_digest(arguments),
            });
        }
        turn.step = turn.step.checked_add(1).ok_or(Rejection::Overflow)?;
        turn.generating = false;
        turn.draft.clear();
        turn.budget.charge(usage.total_tokens);
        let (n, step) = (turn.id, turn.step);
        self.append(
            n,
            Entry::Model {
                step,
                id,
                items,
                usage,
            },
        )
    }

    pub(super) fn intent(&mut self, mut intent: Intent) -> Result<(), Rejection> {
        if !intent.policy.permitted
            || self.waiting()
            || self.declined(intent.call)
            || self.quarantined(&intent)
        {
            return Err(Rejection::Denied);
        }
        if intent.attempt == 0 {
            return Err(Rejection::CallMismatch);
        }
        // A retry cannot silently replace the persisted logical effect key.
        if let Some(key) = self.env.ids.effect {
            if intent.key.is_some_and(|old| old != key) {
                return Err(Rejection::Conflict);
            }
            intent.key = Some(key);
        }
        if matches!(
            intent.policy.execution,
            Execution::AcpWritable | Execution::AcpReadOnly
        ) && intent.key.is_none()
        {
            return Err(Rejection::MissingId);
        }
        let external = matches!(self.view.head.spec.agent, AgentRef::External { .. });
        let now = self.env.now_ms;
        let turn = self.turn()?;
        if turn.budget.deadline_ms.is_some_and(|d| d <= now) {
            return Err(Rejection::Exhausted);
        }
        let inflight = PendingCall::InFlight(intent.clone());
        if external {
            if turn
                .pending
                .iter()
                .any(|p| matches!(p,PendingCall::InFlight(i) if i.call == intent.call))
            {
                return Err(Rejection::CallMismatch);
            }
            turn.pending.push_back(inflight);
        } else {
            let slot = turn
                .pending
                .iter_mut()
                .find(|p| matches!(p, PendingCall::Proposed { .. }))
                .ok_or(Rejection::CallMismatch)?;
            if !matches!(slot, PendingCall::Proposed {call,tool,args_digest}
                if *call == intent.call && *tool == intent.policy.tool && *args_digest == intent.policy.args_digest)
            {
                return Err(Rejection::CallMismatch);
            }
            *slot = inflight;
        }
        if let Some(claim) = &intent.claim {
            turn.claims.insert(claim.clone());
        }
        let n = turn.id;
        self.append(n, Entry::Intent(intent))
    }

    // Cross-session acquisition is the tree actor's job. A local unresolved
    // effect still fences overlapping writes after its own turn has ended.
    fn quarantined(&self, intent: &Intent) -> bool {
        if matches!(intent.effect, EffectClass::Pure | EffectClass::ReadOnly)
            && !matches!(
                intent.policy.execution,
                Execution::Shell | Execution::Mcp | Execution::AcpWritable
            )
        {
            return false;
        }
        let target = intent.claim.as_ref().unwrap_or(&ResourceClaim::Unknown);
        self.view.gates.values().any(|gate| {
            gate.answer.is_none()
                && matches!(&gate.ask, Ask::ConfirmEffect {claim,..} if claim.overlaps(target))
        })
    }

    fn declined(&self, call: CallId) -> bool {
        self.view.gates.values().any(|gate| {
            gate.turn == self.view.state.last_turn
                && matches!(gate.ask, Ask::Approval {call:id,..} if id == call)
                && !matches!(gate.answer, Some(Answer::Accept | Answer::AcceptForSession))
        })
    }

    /// Only the first outstanding call may publish. A worker that finished
    /// early stays buffered at the actor until its predecessor commits.
    pub(super) fn complete(
        &mut self,
        call: CallId,
        attempt: AttemptNo,
        completion: Completion,
    ) -> Result<(), Rejection> {
        let turn = self.turn()?;
        let claim = match turn.pending.pop_front() {
            Some(PendingCall::InFlight(intent))
                if (intent.call, intent.attempt) == (call, attempt) =>
            {
                intent.claim
            }
            // Attempt zero records refusal before any physical dispatch.
            Some(PendingCall::Proposed { call: id, .. })
                if id == call && attempt == 0 && matches!(completion, Completion::Err(_)) =>
            {
                None
            }
            _ => return Err(Rejection::CallMismatch),
        };
        let n = turn.id;
        let result = match completion {
            Completion::Ok(text) => ToolResult::Ok(self.capture(text)),
            Completion::Err(text) => ToolResult::Err(self.capture(text)),
            Completion::Interrupted => ToolResult::Interrupted,
            Completion::EffectUnknown => ToolResult::EffectUnknown,
        };
        let uncertain = result == ToolResult::EffectUnknown;
        self.append(
            n,
            Entry::Outcome {
                call,
                attempt,
                result,
            },
        )?;
        if uncertain {
            self.open_gate(Ask::ConfirmEffect {
                call,
                claim: claim.unwrap_or(ResourceClaim::Unknown),
            })?;
        }
        Ok(())
    }

    fn capture(&mut self, text: String) -> ToolOutput {
        let (output, bytes) = ToolOutput::capture(text);
        if let (Some(key), Some(bytes)) = (output.blob(), bytes) {
            self.change.blobs.insert(key, bytes);
        }
        output
    }

    pub(super) fn child(&mut self, call: CallId, brief: String) -> Result<(), Rejection> {
        let session = self.env.ids.child.ok_or(Rejection::MissingId)?;
        if session == self.view.head.spec.id || brief.len() > MAX_BYTES || brief.trim().is_empty() {
            return Err(Rejection::InvalidInput);
        }
        let turn = self.turn()?;
        let Some(slot) = turn.pending.front_mut() else {
            return Err(Rejection::CallMismatch);
        };
        if !matches!(slot, PendingCall::InFlight(intent) if intent.call == call) {
            return Err(Rejection::CallMismatch);
        }
        *slot = PendingCall::Child {
            call,
            session,
            lent: std::mem::take(&mut turn.claims),
        };
        let n = turn.id;
        let key = BlobRef::of(brief.as_bytes());
        self.change.blobs.insert(key, brief.into_bytes());
        self.append(
            n,
            Entry::Child {
                call,
                session,
                brief: key,
            },
        )
    }

    pub(super) fn child_end(
        &mut self,
        call: CallId,
        session: SessionId,
        outcome: Outcome,
        summary: String,
        artifacts: Vec<BlobRef>,
    ) -> Result<(), Rejection> {
        if summary.len() > MAX_BYTES {
            return Err(Rejection::InvalidInput);
        }
        let turn = self.turn()?;
        let Some(PendingCall::Child {
            call: expected,
            session: id,
            lent,
        }) = turn.pending.pop_front()
        else {
            return Err(Rejection::CallMismatch);
        };
        if (expected, id) != (call, session) {
            return Err(Rejection::CallMismatch);
        }
        turn.claims = lent;
        let n = turn.id;
        self.append(
            n,
            Entry::ChildEnd {
                call,
                outcome,
                summary,
                artifacts,
            },
        )
    }

    pub(super) fn close_unstarted(&mut self) -> Result<(), Rejection> {
        let n = self.turn()?.id;
        while let Some(pending) = self.turn()?.pending.pop_front() {
            let PendingCall::Proposed { call, .. } = pending else {
                return Err(Rejection::Busy);
            };
            self.append(
                n,
                Entry::Outcome {
                    call,
                    attempt: 0,
                    result: ToolResult::Interrupted,
                },
            )?;
        }
        Ok(())
    }
}
