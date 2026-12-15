//! Session topic records, attention state, and inbound routing decisions.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TopicStatus {
    Active,
    WaitingUser,
    Suspended,
    Resolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicAttention {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<miumiu_core::WorkId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_version: Option<crate::work::AttentionVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_version: Option<u64>,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicRecord {
    pub topic_id: miumiu_core::TopicId,
    pub session_id: String,
    pub revision: u64,
    pub title: String,
    pub status: TopicStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_works: Vec<miumiu_core::WorkId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_attention: Option<TopicAttention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_pin: Option<mmdb::context::RecordPin>,
    #[serde(default)]
    pub compacted_through_seq: u64,
    #[serde(default)]
    pub last_turn_seq: u64,
    pub created_at_ts: u64,
    pub updated_at_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TopicRouteKind {
    Continue,
    Switch,
    NewTopic {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
    },
    Ambiguous {
        candidates: Vec<miumiu_core::TopicId>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TopicRouteSource {
    ExplicitAnchor,
    ColdStart,
    ModelRouter,
    Fallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicRouteDecision {
    pub focus_topic_id: miumiu_core::TopicId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_topic_ids: Vec<miumiu_core::TopicId>,
    pub kind: TopicRouteKind,
    pub source: TopicRouteSource,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_route_decision_round_trips_json() {
        let focus = miumiu_core::TopicId::new();
        let ref_id = miumiu_core::TopicId::new();
        let decision = TopicRouteDecision {
            focus_topic_id: focus,
            referenced_topic_ids: vec![ref_id],
            kind: TopicRouteKind::NewTopic {
                title: "Refactor router".into(),
                project_id: Some("proj-1".into()),
            },
            source: TopicRouteSource::ModelRouter,
        };
        let encoded = serde_json::to_value(&decision).unwrap();
        assert_eq!(encoded["source"], "model_router");
        assert_eq!(encoded["kind"]["kind"], "new_topic");
        let decoded: TopicRouteDecision = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, decision);
    }
}
