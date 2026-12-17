//! Content-free bindings between native evidence and its canonical runtime original.
//!
//! Only the read side remains: nothing in production pins new evidence since the
//! Dream/Lawyer pipeline was deleted, but pins already stored still resolve,
//! guard session clearing, and are cleaned up by purge.
use mmdb::RecordState;
use mmdb::memory::{EvidenceId, MemoryStore, PurgeReceipt, RecordRef};
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use crate::runtime::store::{RuntimeSourceKind, RuntimeStore};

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

/// Called under the host's evidence gate. Recheck native erasure after
/// resolving storage-owned bytes even when a valid pin and original still exist.
pub fn resolve_evidence(
    memory: &MemoryStore,
    state: &StateStore,
    evidence_id: EvidenceId,
) -> anyhow::Result<(CanonicalRuntimeSourcePin, Vec<u8>)> {
    resolve_evidence_with(memory, state, evidence_id, |pin| read_runtime_source(state, pin))
}

fn resolve_evidence_with(
    memory: &MemoryStore,
    state: &StateStore,
    evidence_id: EvidenceId,
    read: impl FnOnce(&CanonicalRuntimeSourcePin) -> anyhow::Result<Vec<u8>>,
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
    let bytes = pin.verify(read(&pin)?)?;
    let current = memory
        .inspect_evidence(evidence_id)?
        .ok_or_else(|| anyhow::anyhow!("evidence became unavailable"))?;
    anyhow::ensure!(
        current.availability.state != RecordState::Purged && current.text.is_some(),
        "evidence was purged while resolving its canonical runtime source"
    );
    Ok((pin, bytes))
}

impl CanonicalRuntimeSourcePin {
    pub fn verify(&self, bytes: Vec<u8>) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(
            bytes.len() as u64 == self.byte_len
                && blake3::hash(&bytes).as_bytes() == &self.content_digest,
            "canonical runtime source digest no longer matches its evidence pin"
        );
        Ok(bytes)
    }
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

fn read_runtime_source(
    state: &StateStore,
    pin: &CanonicalRuntimeSourcePin,
) -> anyhow::Result<Vec<u8>> {
    let source = match &pin.source {
        CanonicalRuntimeSourceKind::ConversationItem {
            item_id,
            item_revision,
        } => RuntimeSourceKind::ConversationItem {
            item_id: item_id.clone(),
            item_revision: *item_revision,
        },
        CanonicalRuntimeSourceKind::ToolCall { tool_call_id } => RuntimeSourceKind::ToolCall {
            tool_call_id: tool_call_id.clone(),
        },
    };
    RuntimeStore::resolve_source(
        state,
        &pin.session_id,
        &pin.run_id,
        pin.observed_state_revision,
        &source,
    )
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

    /// Pin `evidence_id` to the current revision of one conversation item.
    pub(crate) fn pin_conversation_item(
        state: &StateStore,
        evidence_id: EvidenceId,
        session_id: &str,
        run_id: &str,
        item_id: &str,
    ) -> anyhow::Result<CanonicalRuntimeSourcePin> {
        let snapshot = RuntimeStore::conversation_source(state, session_id, run_id, item_id)?
            .ok_or_else(|| anyhow::anyhow!("canonical conversation source is unavailable"))?;
        let RuntimeSourceKind::ConversationItem { item_id, item_revision } = snapshot.source else {
            anyhow::bail!("conversation source resolved to a tool call");
        };
        let pin = CanonicalRuntimeSourcePin {
            session_id: snapshot.session_id,
            run_id: snapshot.run_id,
            observed_state_revision: snapshot.observed_state_revision,
            source: CanonicalRuntimeSourceKind::ConversationItem { item_id, item_revision },
            content_digest: *blake3::hash(&snapshot.bytes).as_bytes(),
            byte_len: snapshot.bytes.len() as u64,
        };
        persist_pin(state, evidence_id, &pin)?;
        Ok(pin)
    }
}

#[cfg(test)]
mod operator_source_tests {
    use mmdb::{Actor, Database, Scope, TemporalFacts};
    use mmdb::memory::{EvidenceClass, EvidenceLifecycle, NewEvidence, OperationContext, RecordRef};
    use mmdb::{StateStore, StoreFormatDescriptor};
    use super::test_support::persist_pin;
    use super::{resolve_evidence_with, CanonicalRuntimeSourceKind, CanonicalRuntimeSourcePin};

    #[test]
    fn a_valid_original_pin_cannot_reveal_bytes_after_the_native_record_is_purged() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open_path(
            dir.path().join("state"),
            0,
            &StoreFormatDescriptor::new("test-state-v1").unwrap(),
        )
        .unwrap();
        let memory = Database::create(dir.path().join("memory")).unwrap().memory().clone();
        let original = b"only accessible to the operator";
        let id = memory
            .capture_evidence(
                OperationContext::new(Actor::User),
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(1),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "bounded representation".into(),
                },
            )
            .unwrap()
            .id;
        let pin = CanonicalRuntimeSourcePin {
            session_id: "chat".into(),
            run_id: "one".into(),
            observed_state_revision: 2,
            source: CanonicalRuntimeSourceKind::ConversationItem {
                item_id: "m".into(),
                item_revision: 1,
            },
            content_digest: *blake3::hash(original).as_bytes(),
            byte_len: original.len() as u64,
        };
        persist_pin(&state, id, &pin).unwrap();
        assert!(resolve_evidence_with(&memory, &state, id, |_| Ok(vec![b'X'; original.len()])).is_err());
        let (p, bytes) = resolve_evidence_with(&memory, &state, id, |p| {
            assert_eq!(p, &pin);
            Ok(original.to_vec())
        })
        .unwrap();
        assert_eq!(p, pin);
        assert_eq!(bytes, original);
        let err = resolve_evidence_with(&memory, &state, id, |_| {
            let preview = memory.preview_purge(Actor::Operator, RecordRef::Evidence(id))?;
            memory.commit_purge(OperationContext::new(Actor::Operator), preview)?;
            Ok(original.to_vec())
        })
        .unwrap_err();
        assert!(err.to_string().contains("purged while resolving"));
        assert!(resolve_evidence_with(&memory, &state, id, |_| panic!(
            "purged sources must not be read"
        ))
        .is_err());
    }
}
