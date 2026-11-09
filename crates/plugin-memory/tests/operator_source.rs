use mmdb::native_memory::{
    Actor, EvidenceClass, EvidenceLifecycle, MemoryDatabase, NewEvidence, OperationContext,
    RecordRef, Scope, TemporalFacts,
};
use mmdb::{StateStore, StoreFormatDescriptor};
use plugin_memory::sources::{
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
    let memory = MemoryDatabase::create(dir.path().join("memory")).unwrap();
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
