//! Build a fresh package for each external dispatch. Never copy the model
//! window: it contains tool output and provider-specific private context.
use super::{
    coordinator::TurnRequest, drivers::NativeBinding, ledger::AttemptRecord, Candidate, HarnessSelection, RoutingDecision,
};
use crate::llm::types::{content_parts_text, ChatContentPart};
use crate::runtime::{
    context::ContextTurn,
    conversation::{ConversationDisposition, ConversationItemContent, ConversationStatus},
};
use anyhow::{ensure, Result};
use mmdb::context::{RecordPin, TurnState, TurnStatus, MAX_CONTEXT_SOURCES};
use serde_json::json;

pub(crate) struct Package {
    pub prompt: String,
    pub sources: Vec<RecordPin>,
    pub epoch: u64,
}

impl AttemptRecord {
    /// The audience, authority and executable must match. A handoff can
    /// contain material from another driver, so it never seeds a continuation.
    pub(super) fn can_continue_chat(
        &self,
        req: &TurnRequest<'_>,
        decision: &RoutingDecision,
        candidate: &Candidate,
        orders_digest: Option<&str>,
    ) -> bool {
        let Some(previous) = &self.scope.run else { return false };
        self.previous.is_none()
            && self.handoff.is_none()
            && self.pending_actions.is_empty()
            && self.work.is_none()
            && previous.parent_run_id.is_none()
            && previous.session_id == req.run.session_id
            && previous.topic_id == req.run.topic_id
            && previous.profile_id == req.run.profile_id
            && previous.profile_revision == req.run.profile_revision
            && previous.feature_digest == req.run.feature_digest
            && self.decision.selected == decision.selected
            && self.decision.profile_rev == decision.profile_rev
            && self.scope.mode == candidate.mode
            && self.scope.host == decision.host
            && self.scope.workspace == decision.workspace
            && self.scope.checkout_revision == candidate.checkout_revision
            && self.scope.disclose_history == req.selection.disclose_history
            && self.scope.disclose_standing_orders == req.selection.disclose_standing_orders
            && self.scope.standing_orders_digest.as_deref() == orders_digest
            && self.native.as_ref().is_some_and(|binding| binding.profile_rev == candidate.profile_rev)
    }

    /// Last success alone can precede a failed turn, undo or clear. Require
    /// the immediately preceding completed turn and its still-current guards.
    async fn adjacent(&self, context: &ContextTurn, epoch: u64) -> Result<bool> {
        if self.scope.epoch != epoch || self.scope.sources.is_empty() || self.scope.sources.len() >= MAX_CONTEXT_SOURCES {
            return Ok(false);
        }
        let previous = context.coordinator.turn_state(&self.session_id, &self.key.run_id).await?;
        Ok(matches!(previous, Some(TurnState::Closed(turn))
            if turn.outcome.status == TurnStatus::Completed
                && turn.closed_sequence.checked_add(1) == context.user.history_sequence))
    }
}

impl Package {
    pub async fn chat(
        context: &ContextTurn,
        selection: &HarnessSelection,
        orders: &str,
        canonical: &[ChatContentPart],
        continuation: Option<&AttemptRecord>,
    ) -> Result<(Self, Option<NativeBinding>)> {
        let owner = &context.coordinator;
        let epoch = owner.availability_epoch().await?;
        ensure!(
            canonical
                .iter()
                .all(|p| matches!(p, ChatContentPart::Text { .. })),
            "this external profile requires text input"
        );
        let mut sources = vec![context.user.pin.clone()];
        let mut messages = Vec::new();
        let resume = match continuation {
            Some(last) if last.adjacent(context, epoch).await? => {
                // The remote session still depends on every earlier source.
                // Guard them locally without copying their text to the wire.
                sources.extend_from_slice(&last.scope.sources);
                last.native.clone()
            }
            _ => None,
        };
        if resume.is_none() && selection.disclose_history {
            let reader = owner.session_reader(&context.run.session_id).await?;
            let mut bytes = 0usize;
            for slot in (reader.len().saturating_sub(12)..reader.len()).rev() {
                let turn = reader.turn(slot).await?;
                if turn.run_id == context.run.run_id
                    || turn.disposition != ConversationDisposition::Visible
                    || turn.status != ConversationStatus::Completed
                {
                    continue;
                }
                let mut items = Vec::new();
                for item in turn.items {
                    let (role, text) = match item.content {
                        ConversationItemContent::UserMessage { text, .. } => ("user", text),
                        ConversationItemContent::AssistantMessage { text } => ("assistant", text),
                        _ => continue,
                    };
                    let Some(pin) = item.source else {
                        continue;
                    };
                    if role == "assistant"
                        && !owner
                            .can_export_chat(&context.run, pin.clone())
                            .await
                            .unwrap_or(false)
                    {
                        continue;
                    }
                    if text.len() > 32 * 1024 || bytes + text.len() > 64 * 1024 {
                        continue;
                    }
                    bytes += text.len();
                    items.push(json!({"role":role,"text":text,"source":pin}));
                    sources.push(pin);
                }
                messages.push(json!({"run":turn.run_id,"items":items}));
            }
            ensure!(
                reader.current().await?,
                "conversation changed during disclosure"
            );
            messages.reverse();
        }
        let question = content_parts_text(canonical);
        let standing_orders = (resume.is_none() && selection.disclose_standing_orders).then_some(orders);
        let prompt = serde_json::to_string(
            &json!({"task":question,"standing_instructions":standing_orders,"previous_visible_messages":messages}),
        )?;
        ensure!(
            prompt.len() <= 192 * 1024,
            "external input exceeds context budget"
        );
        ensure!(
            owner.availability_epoch().await? == epoch,
            "disclosure authorization changed"
        );
        Ok((Self { prompt, sources, epoch }, resume))
    }
}
