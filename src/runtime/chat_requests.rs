//! Durable identity for a root human chat request. A duplicate is a receipt,
//! never permission to replay the model. Only the daemon ingress mints origin.
use crate::llm::types::ChatContentPart;
use crate::runtime::run::RunContext;
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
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

pub(crate) fn submission_digest(
    canonical: &[ChatContentPart],
    model: &[ChatContentPart],
    selection: &crate::harness::HarnessSelection,
) -> anyhow::Result<String> {
    if selection.is_default() {
        return content_digest(canonical, model);
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(
            "harness-selection-v1",
            canonical,
            model,
            selection
        ))?)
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
    let Some(receipt) = find(state, session, message)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        receipt.content_digest == digest,
        "messageId content conflict"
    );
    Ok(Some(receipt))
}

pub(crate) fn find(
    state: &StateStore,
    session: &str,
    message: &str,
) -> anyhow::Result<Option<ChatRequestReceipt>> {
    let Some(entry) = state.get(NS, key(session, message))? else {
        return Ok(None);
    };
    let receipt: ChatRequestReceipt = serde_json::from_value(entry.value)?;
    anyhow::ensure!(
        receipt.schema_version == 1
            && receipt.session_id == session
            && receipt.message_id == message,
        "invalid chat request receipt"
    );
    state.confirm_durable()?;
    Ok(Some(receipt))
}

/// The origin token can only be made in the daemon's authenticated chat route.
/// Persist the fixed Run before any model or tool can execute.
#[cfg(test)]
pub(crate) fn accept(
    _origin: crate::daemon::HumanMessageOrigin,
    state: Arc<StateStore>,
    receipt: ChatRequestReceipt,
) -> anyhow::Result<HumanInputReceipt> {
    let writes = receipt_mutations(&state, &receipt)?;
    state.apply_namespaced(writes)?;
    Ok(admitted(state, receipt))
}

pub(crate) fn admitted(state: Arc<StateStore>, receipt: ChatRequestReceipt) -> HumanInputReceipt {
    HumanInputReceipt { receipt, state }
}

pub(crate) fn receipt_mutations(
    state: &StateStore,
    receipt: &ChatRequestReceipt,
) -> anyhow::Result<Vec<NamespacedStateMutation>> {
    let latest = latest_key(&receipt.session_id);
    let revision = state.get(NS, &latest)?.map_or(0, |r| r.revision);
    Ok(vec![
        StateMutation::Put {
            key: key(&receipt.session_id, &receipt.message_id).into_bytes(),
            value: serde_json::to_value(&receipt)?,
            expected_revision: Some(0),
        },
        StateMutation::Put {
            key: latest.into_bytes(),
            value: serde_json::to_value(&receipt)?,
            expected_revision: Some(revision),
        },
    ]
    .into_iter()
    .map(|m| NamespacedStateMutation::new(NS, m))
    .collect())
}

fn latest_key(session: &str) -> String {
    format!("latest/{}", blake3::hash(session.as_bytes()).to_hex())
}

pub(crate) fn latest(
    state: &StateStore,
    session: &str,
) -> anyhow::Result<Option<ChatRequestReceipt>> {
    state
        .get(NS, latest_key(session))?
        .map(|row| Ok(serde_json::from_value(row.value)?))
        .transpose()
}
