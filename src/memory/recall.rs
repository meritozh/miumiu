//! Bounded, source-cited prompt material. The full canonical bytes remain
//! reachable only through an operator-authorized evidence source read.
use super::sources::{evidence_source_pin, CanonicalRuntimeSourcePin};
use mmdb::native_memory::{
    EvidenceId, RecallCitation, RecallEvidenceCitation, RecordRef, Scope, TemporalFacts,
};
use mmdb::StateStore;
use serde::{Deserialize, Serialize};
use std::fmt;
pub const MAX_NATIVE_SOURCE_PROJECTION_BYTES: usize = mmdb::native_memory::MAX_EVIDENCE_TEXT_BYTES;
pub const MAX_NATIVE_RECALL_QUERY_BYTES: usize = mmdb::native_memory::MAX_RECALL_QUERY_BYTES;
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

/// Runtime conversation/tool records remain the exact canonical source.
/// Native evidence preserves exact text up to its dedicated 1 MiB payload
/// bound while indexing only a deterministic bounded term set. Sources above
/// that payload bound use an explicit digest-marked projection and remain
/// resolvable through their canonical runtime source pin.
pub fn bounded_native_source_text(text: &str) -> String {
    if text.len() <= MAX_NATIVE_SOURCE_PROJECTION_BYTES {
        return text.to_string();
    }
    let marker = format!(
        "\n[truncated for native evidence; original_bytes={}; blake3={}]",
        text.len(),
        blake3::hash(text.as_bytes()).to_hex()
    );
    let mut end = MAX_NATIVE_SOURCE_PROJECTION_BYTES.saturating_sub(marker.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &text[..end], marker)
}

pub fn bounded_native_recall_query(text: &str) -> String {
    if text.len() <= MAX_NATIVE_RECALL_QUERY_BYTES {
        return text.to_string();
    }
    let marker = format!(
        "\n[truncated for native recall; original_bytes={}; blake3={}]",
        text.len(),
        blake3::hash(text.as_bytes()).to_hex()
    );
    let mut end = MAX_NATIVE_RECALL_QUERY_BYTES.saturating_sub(marker.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &text[..end], marker)
}
