//! Public wire data; authority and execution handles never cross this boundary.
use crate::work::{ContentRecord, WorkPhase};
use mmdb::context::{PayloadPage, RecordPin};
use serde::{Deserialize, Serialize};

pub const WORK_STORE_HEADER: &str = "x-miumiu-work-store";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    pub phase: Option<WorkPhase>,
    pub after: Option<String>,
    #[serde(default)]
    pub limit: usize,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SequenceQuery {
    #[serde(default)]
    pub after: u64,
    #[serde(default)]
    pub limit: usize,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationQuery {
    #[serde(default)]
    pub unread: bool,
    pub after: Option<String>,
    #[serde(default)]
    pub limit: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactQuery {
    pub version: u64,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "body_page")]
    pub limit: usize,
}
fn body_page() -> usize {
    64 * 1024
}
#[derive(Debug, Serialize, Deserialize)]
pub struct ArtifactResponse {
    pub record: ContentRecord,
    pub page: PayloadPage,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentRequest {
    pub pin: RecordPin,
    pub offset: u64,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkExecutionView {
    #[serde(flatten)]
    pub detail: crate::work::WorkExecutionDetail,
    #[serde(default)]
    pub harness: Option<super::harness::HarnessRunView>,
}
