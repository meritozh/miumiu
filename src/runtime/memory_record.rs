use mmdb::native_memory::{
    ArtifactCollectionId, ArtifactPassageId, ArtifactSnapshotId, ClaimId, EntityId, EvidenceId,
    InspectedRecord, ProposalId, ProposalReviewCaseId, RecordRef, RelationId,
};
use ulid::Ulid;

/// Stable, copyable operator identifier for a native memory record.
///
/// Native ids overlap across record families, so the family prefix is part of
/// the identifier accepted by user-facing inspect/retract surfaces.
pub fn record_ref_label(record: RecordRef) -> String {
    match record {
        RecordRef::Evidence(id) => format!("evidence:{id}"),
        RecordRef::Claim(id) => format!("claim:{id}"),
        RecordRef::Entity(id) => format!("entity:{id}"),
        RecordRef::SemanticRelation(id) => format!("relation:{id}"),
        RecordRef::Proposal(id) => format!("proposal:{id}"),
        RecordRef::ProposalReview(id) => format!("review:{id}"),
        RecordRef::ArtifactCollection(id) => format!("artifact-collection:{id}"),
        RecordRef::ArtifactSnapshot(id) => format!("artifact-snapshot:{id}"),
        RecordRef::ArtifactPassage(id) => format!("artifact-passage:{id}"),
    }
}

pub fn parse_record_ref(value: &str) -> anyhow::Result<RecordRef> {
    let (kind, raw_id) = value
        .trim()
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!(record_id_grammar()))?;
    anyhow::ensure!(!raw_id.is_empty(), "memory id must not be empty");
    let id: Ulid = raw_id
        .parse()
        .map_err(|_| anyhow::anyhow!("memory id is not a valid ULID"))?;
    match kind {
        "evidence" => Ok(RecordRef::Evidence(EvidenceId(id))),
        "claim" => Ok(RecordRef::Claim(ClaimId(id))),
        "entity" => Ok(RecordRef::Entity(EntityId(id))),
        "relation" => Ok(RecordRef::SemanticRelation(RelationId(id))),
        "proposal" => Ok(RecordRef::Proposal(ProposalId(id))),
        "review" => Ok(RecordRef::ProposalReview(ProposalReviewCaseId(id))),
        "artifact-collection" => Ok(RecordRef::ArtifactCollection(ArtifactCollectionId(id))),
        "artifact-snapshot" => Ok(RecordRef::ArtifactSnapshot(ArtifactSnapshotId(id))),
        "artifact-passage" => Ok(RecordRef::ArtifactPassage(ArtifactPassageId(id))),
        _ => anyhow::bail!(record_id_grammar()),
    }
}

fn record_id_grammar() -> &'static str {
    "memory id must use evidence:, claim:, entity:, relation:, proposal:, review:, artifact-collection:, artifact-snapshot:, or artifact-passage:"
}

pub fn inspected_record_revision(record: &InspectedRecord) -> u64 {
    match record {
        InspectedRecord::Evidence(record) => record.availability.revision,
        InspectedRecord::Claim(record) => record.header.revision,
        InspectedRecord::Entity(record) => record.header.revision,
        InspectedRecord::SemanticRelation(record) => record.header.revision,
        InspectedRecord::Proposal(record) => record.header.revision,
        InspectedRecord::ProposalReview(record) => record.header.revision,
        InspectedRecord::ArtifactCollection(record) => record.availability.revision,
        InspectedRecord::ArtifactSnapshot(record) => record.availability.revision,
        InspectedRecord::ArtifactPassage(record) => record.availability.revision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_record_labels_round_trip_without_guessing_the_record_family() {
        for record in [
            RecordRef::Evidence(EvidenceId::new()),
            RecordRef::Claim(ClaimId::new()),
            RecordRef::Entity(EntityId::new()),
            RecordRef::SemanticRelation(RelationId::new()),
            RecordRef::Proposal(ProposalId::new()),
            RecordRef::ProposalReview(ProposalReviewCaseId::new()),
            RecordRef::ArtifactCollection(ArtifactCollectionId::new()),
            RecordRef::ArtifactSnapshot(ArtifactSnapshotId::new()),
            RecordRef::ArtifactPassage(ArtifactPassageId::new()),
        ] {
            assert_eq!(parse_record_ref(&record_ref_label(record)).unwrap(), record);
        }
    }

    #[test]
    fn bare_or_unknown_ids_are_rejected() {
        let id = Ulid::new();
        assert!(parse_record_ref(&id.to_string()).is_err());
        assert!(parse_record_ref(&format!("node:{id}")).is_err());
    }
}
