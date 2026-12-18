//! Build a fresh package for each external dispatch. Never copy the model
//! window: it contains tool output and provider-specific private context.
use super::HarnessSelection;
use crate::llm::types::{content_parts_text, ChatContentPart};
use crate::runtime::{
    context::ContextTurn,
    conversation::{ConversationDisposition, ConversationItemContent, ConversationStatus},
};
use anyhow::{ensure, Result};
use mmdb::context::RecordPin;
use serde_json::json;

pub(crate) struct Package {
    pub prompt: String,
    pub sources: Vec<RecordPin>,
    pub epoch: u64,
}

impl Package {
    pub async fn chat(
        context: &ContextTurn,
        selection: &HarnessSelection,
        orders: &str,
        canonical: &[ChatContentPart],
    ) -> Result<Self> {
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
        if selection.disclose_history {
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
        let standing_orders = selection.disclose_standing_orders.then_some(orders);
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
        Ok(Self {
            prompt,
            sources,
            epoch,
        })
    }
}
