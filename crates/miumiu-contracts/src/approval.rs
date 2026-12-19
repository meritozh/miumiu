//! What waits for the owner's answer: `GET /v1/approvals`, and the approval
//! events a session's streams carry.
use crate::{
    harness::AttemptKey,
    permission::{ApprovalDecision, RequestKind},
};
use miumiu_core::WorkId;
use serde::{Deserialize, Serialize};

/// One request waiting for the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalView {
    /// Names the request among everything that waits: what `miumiu approve`
    /// takes, and what its resolution carries.
    pub id: String,
    /// The session the owner answers it in: the top of the chain of child
    /// sessions it was asked in. Its events go to this session's streams.
    pub root_session_id: String,
    /// The session it was asked in.
    pub session_id: String,
    /// What the owner is asked to allow.
    pub description: String,
    #[serde(flatten)]
    pub source: ApprovalSource,
}

/// Where a request waits, which says how it is answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ApprovalSource {
    /// An effect of a running attempt, answered with the `decide` control on
    /// that attempt (`POST /v1/harness/attempts/control`).
    Attempt {
        key: AttemptKey,
        /// The attempt's control revision when it was read: a control bound
        /// to an older one is refused as `scope_changed`.
        control_revision: u64,
        approval_id: String,
        action_digest: String,
        kind: RequestKind,
        /// The Work whose round the attempt runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_id: Option<WorkId>,
        expires_at_ms: i64,
    },
    /// A graph run stopped at an approval node, answered with
    /// `POST /graph/runs/{run_id}/approval`: it takes only accept or decline.
    Graph { run_id: String, node_id: String },
}

/// A request that no longer waits, as the streams of its root session
/// announce it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalResolution {
    /// The id its view had.
    pub id: String,
    pub root_session_id: String,
    pub session_id: String,
    /// The owner's answer. None when it ended unanswered: it expired, its
    /// target changed, or the attempt that asked stopped or moved on.
    #[serde(default)]
    pub decision: Option<ApprovalDecision>,
}

/// Everything that waits for the owner, from `GET /v1/approvals`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalList {
    pub approvals: Vec<ApprovalView>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A request names its source beside what every request has, and reads
    /// back the same.
    #[test]
    fn a_request_keeps_its_source_beside_its_common_fields() {
        let key = AttemptKey { run_id: "run-1".into(), attempt_id: "a-1".into(), fence: 1 };
        let attempt = ApprovalView {
            id: "1a2b".into(),
            root_session_id: "chat-1".into(),
            session_id: "chat-1".into(),
            description: "shell · run a command".into(),
            source: ApprovalSource::Attempt {
                key,
                control_revision: 2,
                approval_id: "call-1".into(),
                action_digest: "dig".into(),
                kind: RequestKind::Command,
                work_id: None,
                expires_at_ms: 9,
            },
        };
        let wire = json!({
            "id": "1a2b", "root_session_id": "chat-1", "session_id": "chat-1", "description": "shell · run a command",
            "source": "attempt", "key": {"run_id": "run-1", "attempt_id": "a-1", "fence": 1}, "control_revision": 2,
            "approval_id": "call-1", "action_digest": "dig", "kind": "command", "expires_at_ms": 9
        });
        assert_eq!(serde_json::to_value(&attempt).unwrap(), wire);
        assert_eq!(serde_json::from_value::<ApprovalView>(wire).unwrap(), attempt);

        let graph = json!({"id": "3c4d", "root_session_id": "s", "session_id": "s", "description": "Ship it?", "source": "graph", "run_id": "g-1", "node_id": "ask"});
        let view: ApprovalView = serde_json::from_value(graph.clone()).unwrap();
        assert_eq!(view.source, ApprovalSource::Graph { run_id: "g-1".into(), node_id: "ask".into() });
        assert_eq!(serde_json::to_value(&view).unwrap(), graph);
    }
}
