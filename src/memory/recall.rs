//! Bounded, source-cited prompt material. The full canonical bytes remain
//! reachable only through an operator-authorized evidence source read.
use super::sources::{evidence_source_pin, CanonicalRuntimeSourcePin};
use mmdb::{Scope, TemporalFacts};
use mmdb::memory::{EvidenceId, RecallCitation, RecallEvidenceCitation, RecordRef};
use mmdb::StateStore;
use serde::{Deserialize, Serialize};
use std::fmt;
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCitation {
    pub record: RecordRef,
    pub revision: u64,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub evidence_ids: Vec<EvidenceId>,
    pub evidence: Vec<MemoryEvidenceCitation>,
    pub text: String,
    pub exact_match: bool,
    pub matched_term_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEvidenceCitation {
    #[serde(flatten)]
    pub citation: RecallEvidenceCitation,
    pub canonical_source: Option<CanonicalRuntimeSourcePin>,
}

impl fmt::Debug for MemoryCitation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MemoryCitation")
            .field("record", &self.record)
            .field("revision", &self.revision)
            .field("scope", &self.scope)
            .field("temporal", &self.temporal)
            .field("evidence_ids", &self.evidence_ids)
            .field("evidence", &self.evidence)
            .field(
                "text",
                &format_args!("[redacted; {} bytes]", self.text.len()),
            )
            .field("exact_match", &self.exact_match)
            .field("matched_term_count", &self.matched_term_count)
            .finish()
    }
}

pub fn memory_citation_from_native(
    value: RecallCitation,
    state: &StateStore,
) -> anyhow::Result<MemoryCitation> {
    let evidence = value
        .evidence
        .into_iter()
        .map(|citation| {
            Ok(MemoryEvidenceCitation {
                canonical_source: evidence_source_pin(state, citation.id)?,
                citation,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(MemoryCitation {
        record: value.record,
        revision: value.revision,
        scope: value.scope,
        temporal: value.temporal,
        evidence_ids: value.evidence_ids,
        evidence,
        text: value.text,
        exact_match: value.exact_match,
        matched_term_count: value.matched_term_count,
    })
}
