//! Content-free bindings between native evidence and its canonical runtime original.
//!
//! Only the read side remains, until M3 replaces evidence: nothing in production
//! pins new evidence since the Dream/Lawyer pipeline was deleted. A stored pin
//! still guards session clearing and is cleaned up by purge, but no longer
//! resolves: it names a StateStore revision of a conversation item or tool call,
//! and those originals now live only in mmdb history.
use mmdb::RecordState;
use mmdb::memory::{EvidenceId, MemoryStore, PurgeReceipt, RecordRef};
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const NS_EVIDENCE_SOURCES: &str = "assistant_memory.evidence_sources.v1";
pub const NS_EVIDENCE_SOURCES_BY_SESSION: &str = "assistant_memory.evidence_sources_by_session.v1";
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CanonicalRuntimeSourceKind {
    ConversationItem { item_id: String, item_revision: u64 },
    ToolCall { tool_call_id: String },
}

/// Content-free pointer from native evidence back to the exact canonical
/// runtime record. The digest and byte length verify local resolution without
/// duplicating source content into semantic storage or prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalRuntimeSourcePin {
    pub session_id: String,
    pub run_id: String,
    pub observed_state_revision: u64,
    pub source: CanonicalRuntimeSourceKind,
    pub content_digest: [u8; 32],
    pub byte_len: u64,
}

pub fn evidence_source_session_prefix(session_id: &str) -> Vec<u8> {
    {
        let mut key = Vec::with_capacity(8 + session_id.len());
        key.extend_from_slice(&(session_id.len() as u64).to_be_bytes());
        key.extend_from_slice(session_id.as_bytes());
        key
    }
}

fn evidence_source_session_key(session_id: &str, evidence_id: EvidenceId) -> Vec<u8> {
    let mut key = evidence_source_session_prefix(session_id);
    key.extend_from_slice(evidence_id.to_string().as_bytes());
    key
}

pub fn evidence_source_pin(
    state: &StateStore,
    evidence_id: EvidenceId,
) -> anyhow::Result<Option<CanonicalRuntimeSourcePin>> {
    state
        .get(NS_EVIDENCE_SOURCES, evidence_id.to_string().as_bytes())?
        .map(|entry| serde_json::from_value(entry.value).map_err(Into::into))
        .transpose()
}

/// Called under the host's evidence gate. Evidence that still has its text and
/// a pin is refused all the same: the runtime original a pin names is gone, as
/// conversation items and tool calls live only in mmdb history, which a
/// StateStore revision cannot address.
pub fn resolve_evidence(
    memory: &MemoryStore,
    state: &StateStore,
    evidence_id: EvidenceId,
) -> anyhow::Result<(CanonicalRuntimeSourcePin, Vec<u8>)> {
    let evidence = memory
        .inspect_evidence(evidence_id)?
        .ok_or_else(|| anyhow::anyhow!("evidence is unavailable"))?;
    anyhow::ensure!(
        evidence.availability.state != RecordState::Purged && evidence.text.is_some(),
        "purged evidence cannot resolve a canonical runtime source"
    );
    let pin = evidence_source_pin(state, evidence_id)?
        .ok_or_else(|| anyhow::anyhow!("evidence has no canonical runtime source"))?;
    anyhow::bail!(
        "the canonical runtime source of this evidence ({} in session `{}`) is no longer resolvable",
        match pin.source {
            CanonicalRuntimeSourceKind::ConversationItem { .. } => "a conversation item",
            CanonicalRuntimeSourceKind::ToolCall { .. } => "a tool call",
        },
        pin.session_id
    )
}

/// Join source cleanup to the caller's purge acknowledgement batch.
pub fn purge_cleanup(
    state: &StateStore,
    receipt: &PurgeReceipt,
) -> anyhow::Result<Vec<NamespacedStateMutation>> {
    let mut cleanup = Vec::new();
    let mut purged_evidence = BTreeSet::new();
    if let RecordRef::Evidence(id) = receipt.target.record {
        purged_evidence.insert(id);
    }
    purged_evidence.extend(
        receipt
            .invalidated
            .iter()
            .filter_map(|record| match record.record {
                RecordRef::Evidence(id) => Some(id),
                _ => None,
            }),
    );
    for evidence_id in purged_evidence {
        if let Some(pin) = evidence_source_pin(state, evidence_id)? {
            cleanup.push(NamespacedStateMutation::new(
                NS_EVIDENCE_SOURCES_BY_SESSION,
                StateMutation::Delete {
                    key: evidence_source_session_key(&pin.session_id, evidence_id),
                    expected_revision: None,
                },
            ));
        }
        cleanup.push(NamespacedStateMutation::new(
            NS_EVIDENCE_SOURCES,
            StateMutation::Delete {
                key: evidence_id.to_string().into_bytes(),
                expected_revision: None,
            },
        ));
    }
    Ok(cleanup)
}

/// Production no longer writes pins; tests seed them to exercise the read side.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn persist_pin(
        state: &StateStore,
        evidence_id: EvidenceId,
        pin: &CanonicalRuntimeSourcePin,
    ) -> anyhow::Result<()> {
        state.apply_namespaced(vec![
            NamespacedStateMutation::new(
                NS_EVIDENCE_SOURCES,
                StateMutation::Put {
                    key: evidence_id.to_string().into_bytes(),
                    value: serde_json::to_value(pin)?,
                    expected_revision: Some(0),
                },
            ),
            NamespacedStateMutation::new(
                NS_EVIDENCE_SOURCES_BY_SESSION,
                StateMutation::Put {
                    key: evidence_source_session_key(&pin.session_id, evidence_id),
                    value: serde_json::Value::Null,
                    expected_revision: Some(0),
                },
            ),
        ])?;
        Ok(())
    }

    /// Pin `evidence_id` to a conversation item holding `text`, the way the
    /// retired pipeline did.
    pub(crate) fn pin_conversation_item(
        state: &StateStore,
        evidence_id: EvidenceId,
        session_id: &str,
        run_id: &str,
        text: &str,
    ) -> anyhow::Result<CanonicalRuntimeSourcePin> {
        let pin = CanonicalRuntimeSourcePin {
            session_id: session_id.to_owned(),
            run_id: run_id.to_owned(),
            observed_state_revision: 1,
            source: CanonicalRuntimeSourceKind::ConversationItem { item_id: format!("{run_id}:0"), item_revision: 1 },
            content_digest: *blake3::hash(text.as_bytes()).as_bytes(),
            byte_len: text.len() as u64,
        };
        persist_pin(state, evidence_id, &pin)?;
        Ok(pin)
    }
}
