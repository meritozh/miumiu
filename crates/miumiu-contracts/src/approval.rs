//! What waits for the owner's answer: `GET /v1/approvals`, the answer to one
//! (`POST /v1/approvals/{id}`), and the approval events a session's streams
//! carry.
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

/// Where a request waits. Either is answered by its id
/// (`POST /v1/approvals/{id}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ApprovalSource {
    /// An effect of a running attempt.
    Attempt {
        key: AttemptKey,
        approval_id: String,
        kind: RequestKind,
        /// The Work whose round the attempt runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_id: Option<WorkId>,
        expires_at_ms: i64,
    },
    /// A graph run stopped at an approval node: it takes only accept or
    /// decline.
    Graph { run_id: String, node_id: String },
}

/// The owner's answer to a request that waits (`POST /v1/approvals/{id}`).
/// The daemon decides it where it waits; the reply is its resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalAnswer {
    pub decision: ApprovalDecision,
}

/// A request that no longer waits, as the streams of its root session
/// announce it and as answering it replies.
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
                approval_id: "call-1".into(),
                kind: RequestKind::Command,
                work_id: None,
                expires_at_ms: 9,
            },
        };
        let wire = json!({
            "id": "1a2b", "root_session_id": "chat-1", "session_id": "chat-1", "description": "shell · run a command",
            "source": "attempt", "key": {"run_id": "run-1", "attempt_id": "a-1", "fence": 1},
            "approval_id": "call-1", "kind": "command", "expires_at_ms": 9
        });
        assert_eq!(serde_json::to_value(&attempt).unwrap(), wire);
        assert_eq!(serde_json::from_value::<ApprovalView>(wire).unwrap(), attempt);

        let graph = json!({"id": "3c4d", "root_session_id": "s", "session_id": "s", "description": "Ship it?", "source": "graph", "run_id": "g-1", "node_id": "ask"});
        let view: ApprovalView = serde_json::from_value(graph.clone()).unwrap();
        assert_eq!(view.source, ApprovalSource::Graph { run_id: "g-1".into(), node_id: "ask".into() });
        assert_eq!(serde_json::to_value(&view).unwrap(), graph);
    }

    /// An answer names only its decision.
    #[test]
    fn an_answer_names_only_its_decision() {
        let answer = ApprovalAnswer { decision: ApprovalDecision::AcceptForSession };
        assert_eq!(serde_json::to_value(answer).unwrap(), json!({"decision": "acceptForSession"}));
        assert!(serde_json::from_value::<ApprovalAnswer>(json!({"decision": "accept", "control_revision": 2})).is_err());
    }
}
