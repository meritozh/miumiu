//! Dispatch, insertion and the remote turn's result are three different facts.
//! Acknowledging insertion alone never makes a binding resumable.
use super::*;
use crate::brief::{Disclosure, MAX_BYTES};

#[derive(Debug)]
pub enum ExternalResult {
    Answered(String),
    Failed(String),
    Cancelled,
    Uncertain,
}

impl Decision<'_> {
    pub(super) fn external_prompt(
        &mut self,
        intent: Intent,
        input: Disclosure,
        visibility: u64,
    ) -> Result<(), Rejection> {
        self.ready()?;
        let package = BlobRef::of(input.prompt.as_bytes());
        if !matches!(self.view.head.spec.agent, AgentRef::External { .. })
            || !matches!(
                intent.policy.execution,
                Execution::AcpReadOnly | Execution::AcpWritable
            )
            || intent.policy.target.trim().is_empty()
            || intent.policy.args_digest != package.0
            || input.prompt.is_empty()
            || input.prompt.len() > MAX_BYTES
            || !self.prompt_current(intent.call, input.through)
        {
            return Err(Rejection::InvalidInput);
        }
        self.reserve_model(false)?;
        let call = intent.call;
        self.intent(intent)?;
        let turn = self.turn()?.id;
        self.change.blobs.insert(package, input.prompt.into_bytes());
        self.append(
            turn,
            Entry::ExternalPrompt {
                call,
                package,
                through: input.through,
                visibility,
            },
        )
    }

    // A retry may have waited for an explicit Owner decision. Only that
    // gate and its verdict can follow the exact input used for this package.
    fn prompt_current(&self, call: CallId, through: Seq) -> bool {
        if through == self.view.state.seq {
            return true;
        }
        let [.., ask, answer] = self.view.window.as_slice() else {
            return false;
        };
        matches!((&ask.entry, &answer.entry),
            (Entry::Gate { gate, ask: Ask::Approval { call: id, .. } },
             Entry::Verdict { gate: resolved, answer: Answer::Accept | Answer::AcceptForSession, .. })
                if ask.seq.checked_sub(1) == Some(through) && *id == call && gate == resolved)
    }

    pub(super) fn external_update(&mut self, update: ExternalUpdate) -> Result<(), Rejection> {
        let turn = self.turn()?;
        let Some(PendingCall::InFlight(intent)) = turn.pending.front_mut() else {
            return Err(Rejection::CallMismatch);
        };
        if !matches!(
            intent.policy.execution,
            Execution::AcpWritable | Execution::AcpReadOnly
        ) {
            return Err(Rejection::CallMismatch);
        }
        let (id, call) = (turn.id, intent.call);
        if matches!(update, ExternalUpdate::Widened { .. }) {
            // Recovery must quarantine effects even if the original intent was plan-only.
            intent.policy.execution = Execution::AcpWritable;
            intent.effect = crate::EffectClass::NonIdempotentWrite;
        }
        if let ExternalUpdate::Accepted { message_id } = &update {
            if message_id.is_empty()
                || !matches!(self.view.window.last().map(|r| &r.entry),
                Some(Entry::ExternalPrompt {call: pending, ..}) if *pending == call)
            {
                return Err(Rejection::CallMismatch);
            }
        }
        self.append(id, Entry::External { call, update })
    }

    pub(super) fn external_end(
        &mut self,
        result: ExternalResult,
        usage: Usage,
    ) -> Result<(), Rejection> {
        if !matches!(self.view.head.spec.agent, AgentRef::External { .. }) {
            return Err(Rejection::Denied);
        }
        let turn = self.turn()?;
        let stopped = turn.state == TurnState::Stopping;
        let Some(PendingCall::InFlight(intent)) = turn.pending.front() else {
            return Err(Rejection::CallMismatch);
        };
        let (id, call, attempt) = (turn.id, intent.call, intent.attempt);
        let (completion, outcome) = match result {
            ExternalResult::Answered(text) if !stopped => {
                let accepted = self.view.window.iter().rev().take_while(|r| r.turn == id)
                    .any(|r| matches!(&r.entry, Entry::External {call: c, update: ExternalUpdate::Accepted { .. }} if *c == call));
                if !accepted || text.trim().is_empty() {
                    return Err(Rejection::CallMismatch);
                }
                self.model(None, vec![ModelItem::Text(text)], usage)?;
                (
                    Completion::Ok("External turn ended".into()),
                    Outcome::Completed,
                )
            }
            ExternalResult::Failed(reason) => {
                (Completion::Err(reason.clone()), Outcome::Failed(reason))
            }
            ExternalResult::Uncertain => (Completion::EffectUnknown, Outcome::Interrupted),
            ExternalResult::Cancelled | ExternalResult::Answered(_) => {
                (Completion::Interrupted, Outcome::Cancelled)
            }
        };
        self.complete(call, attempt, completion)?;
        self.finish(if stopped { Outcome::Cancelled } else { outcome }, usage)
    }
}
