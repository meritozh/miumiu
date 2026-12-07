//! Content-free bindings between native evidence and its canonical runtime original.
use mmdb::native_memory::{EvidenceId, MemoryDatabase, PurgeReceipt, RecordRef, RecordState};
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

pub fn persist_evidence_source_pin(
    state: &StateStore,
    evidence_id: EvidenceId,
    pin: &CanonicalRuntimeSourcePin,
) -> anyhow::Result<()> {
    let key = evidence_id.to_string().into_bytes();
    let session_key = evidence_source_session_key(&pin.session_id, evidence_id);
    if let Some(existing) = evidence_source_pin(state, evidence_id)? {
        return confirm_existing(state, &existing, pin, session_key);
    }
    let mutations = vec![
        NamespacedStateMutation::new(
            NS_EVIDENCE_SOURCES,
            StateMutation::Put {
                key: key.clone(),
                value: serde_json::to_value(pin)?,
                expected_revision: Some(0),
            },
        ),
        NamespacedStateMutation::new(
            NS_EVIDENCE_SOURCES_BY_SESSION,
            StateMutation::Put {
                key: session_key.clone(),
                value: serde_json::Value::Null,
                expected_revision: Some(0),
            },
        ),
    ];
    if let Err(error) = state.apply_namespaced(mutations) {
        if let Some(existing) = evidence_source_pin(state, evidence_id)? {
            return confirm_existing(state, &existing, pin, session_key);
        }
        return Err(error.into());
    }
    Ok(())
}

fn confirm_existing(
    state: &StateStore,
    existing: &CanonicalRuntimeSourcePin,
    expected: &CanonicalRuntimeSourcePin,
    session_key: Vec<u8>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        existing == expected,
        "evidence is already pinned to a different canonical runtime source"
    );
    if state
        .get(NS_EVIDENCE_SOURCES_BY_SESSION, &session_key)?
        .is_none()
    {
        state.apply(
            NS_EVIDENCE_SOURCES_BY_SESSION,
            vec![StateMutation::Put {
                key: session_key,
                value: serde_json::Value::Null,
                expected_revision: Some(0),
            }],
        )?;
    }
    state.confirm_durable()?;
    Ok(())
}
/// Called under the host's evidence/session gate. Recheck native erasure after
/// resolving storage-owned bytes even when a valid pin and original still exist.
pub fn resolve_evidence(
    memory: &MemoryDatabase,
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

#[cfg(test)]
mod operator_source_tests {
    use mmdb::native_memory::{
        Actor, EvidenceClass, EvidenceLifecycle, MemoryDatabase, NewEvidence, OperationContext,
        RecordRef, Scope, TemporalFacts,
    };
    use mmdb::{StateStore, StoreFormatDescriptor};
        use super::{
        persist_evidence_source_pin, resolve_evidence, CanonicalRuntimeSourceKind,
        CanonicalRuntimeSourcePin,
    };

    #[test]
    fn a_valid_original_pin_cannot_reveal_bytes_after_the_native_record_is_purged() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open_path(
            dir.path().join("state"),
            0,
            &StoreFormatDescriptor::new("test-state-v1").unwrap(),
        )
        .unwrap();
        let memory = MemoryDatabase::create_context(dir.path().join("memory")).unwrap();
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
        persist_evidence_source_pin(&state, id, &pin).unwrap();
        assert!(resolve_evidence(&memory, &state, id, |_| Ok(vec![b'X'; original.len()])).is_err());
        let (p, bytes) = resolve_evidence(&memory, &state, id, |p| {
            assert_eq!(p, &pin);
            Ok(original.to_vec())
        })
        .unwrap();
        assert_eq!(p, pin);
        assert_eq!(bytes, original);
        let err = resolve_evidence(&memory, &state, id, |_| {
            let preview = memory.preview_purge(Actor::Operator, RecordRef::Evidence(id))?;
            memory.commit_purge(OperationContext::new(Actor::Operator), preview)?;
            Ok(original.to_vec())
        })
        .unwrap_err();
        assert!(err.to_string().contains("purged while resolving"));
        assert!(resolve_evidence(&memory, &state, id, |_| panic!(
            "purged sources must not be read"
        ))
        .is_err());
    }
}
