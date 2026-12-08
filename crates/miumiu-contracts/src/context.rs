//! Source-bound context reads and checkpoint records.
pub use mmdb::context::RecordPin;
use mmdb::context::{HistoryQuery, PayloadPage};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextReadRequest {
    History {
        session: String,
        after: u64,
        limit: usize,
    },
    Source {
        session: String,
        sequence: u64,
        offset: u64,
        limit: usize,
    },
    Read {
        pin: RecordPin,
        offset: u64,
        limit: usize,
    },
    Inspect {
        pin: RecordPin,
    },
    Search {
        query: HistoryQuery,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSourcePage {
    pub pin: RecordPin,
    pub page: PayloadPage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextTextPage {
    pub text: String,
    pub offset: u64,
    pub next_offset: Option<u64>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointSummary {
    pub goal: String,
    pub constraints: Vec<String>,
    pub progress: Vec<String>,
    pub next_step: String,
}
