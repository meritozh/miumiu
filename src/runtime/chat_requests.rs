//! Durable identity for a root human chat request. A duplicate is a receipt,
//! never permission to replay the model. Only the daemon ingress mints origin.
use crate::llm::types::ChatContentPart;
use crate::runtime::run::RunContext;
use mmdb::{StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

const NS: &str = "runtime.chat_requests_v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRequestReceipt {
    pub schema_version: u32,
    pub session_id: String,
    pub message_id: String,
    pub request_id: String,
    pub run: RunContext,
    pub content_digest: String,
}

/// Not serializable or constructible from an arbitrary RunKind::Chat.
#[derive(Clone)]
pub(crate) struct HumanInputReceipt {
    receipt: ChatRequestReceipt,
    state: Arc<StateStore>,
}

impl HumanInputReceipt {
    pub(crate) fn message_id(&self) -> &str {
        &self.receipt.message_id
    }

    pub(crate) fn validate(&self, state: &Arc<StateStore>, run: &RunContext) -> anyhow::Result<()> {
        anyhow::ensure!(
            Arc::ptr_eq(state, &self.state),
            "human input belongs to another runtime"
        );
        anyhow::ensure!(
            run.run_id == self.receipt.run.run_id
                && run.thread_id == self.receipt.session_id
                && run.feature_digest == self.receipt.run.feature_digest
                && run.kind == crate::runtime::run::RunKind::Chat
                && run.parent_run_id.is_none()
                && run.work.is_none(),
            "human input does not belong to this root chat"
        );
        let entry = lookup(
            state,
            &self.receipt.session_id,
            &self.receipt.message_id,
            &self.receipt.content_digest,
        )?;
        anyhow::ensure!(
            entry.is_some_and(|r| r.run.run_id == run.run_id),
            "human input receipt missing"
        );
        Ok(())
    }
}

pub(crate) fn content_digest(
    canonical: &[ChatContentPart],
    model: &[ChatContentPart],
) -> anyhow::Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(canonical, model))?)
    ))
}

fn key(session: &str, message: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(session, message)).expect("string tuple"))
    )
}

pub(crate) fn lookup(
    state: &StateStore,
    session: &str,
    message: &str,
    digest: &str,
) -> anyhow::Result<Option<ChatRequestReceipt>> {
    anyhow::ensure!(
        !message.is_empty() && message.len() <= 128 && !message.chars().any(char::is_control),
        "invalid messageId"
    );
    let Some(entry) = state.get(NS, key(session, message))? else {
        return Ok(None);
    };
    let receipt: ChatRequestReceipt = serde_json::from_value(entry.value)?;
    anyhow::ensure!(
        receipt.schema_version == 1,
        "unsupported chat request version"
    );
    anyhow::ensure!(
        receipt.session_id == session
            && receipt.message_id == message
            && receipt.content_digest == digest,
        "messageId content conflict"
    );
    state.confirm_durable()?;
    Ok(Some(receipt))
}

/// The origin token can only be made in the daemon's authenticated chat route.
/// Persist the fixed Run before any model or tool can execute.
pub(crate) fn accept(
    _origin: crate::daemon::HumanMessageOrigin,
    state: Arc<StateStore>,
    receipt: ChatRequestReceipt,
) -> anyhow::Result<HumanInputReceipt> {
    anyhow::ensure!(
        lookup(
            &state,
            &receipt.session_id,
            &receipt.message_id,
            &receipt.content_digest
        )?
        .is_none(),
        "chat request already accepted"
    );
    state.apply(
        NS,
        vec![StateMutation::Put {
            key: key(&receipt.session_id, &receipt.message_id).into_bytes(),
            value: serde_json::to_value(&receipt)?,
            expected_revision: Some(0),
        }],
    )?;
    Ok(HumanInputReceipt { receipt, state })
}
