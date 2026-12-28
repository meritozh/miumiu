//! Explicit public projections. Provider reasoning, signatures, policy keys
//! and private system/card references are never fields of a client view.
use crate::kernel::SessionSummary;
use miumiu_client as wire;
use miumiu_core::{
    decide::TurnState,
    entry as log,
    session::{AgentRef, HeadRecord, SessionKind},
};

fn head(head: HeadRecord) -> wire::Head {
    let spec = head.spec;
    wire::Head {
        id: spec.id.0,
        parent: match spec.kind {
            SessionKind::Child { parent, .. } => Some(parent.0),
            _ => None,
        },
        project_id: spec.project,
        workspace_root: spec.cwd.to_string_lossy().into_owned(),
        agent: match spec.agent {
            AgentRef::Builtin { route } => route,
            AgentRef::External { profile } => profile,
        },
        model: spec.model.id,
        ceiling: spec.mode_ceiling,
        forked_from: spec
            .forked_from
            .map(|(id, at)| wire::Fork { session: id.0, at }),
        epoch: spec.epoch,
        visible_from: spec.visible_from,
    }
}

pub(super) fn session(row: SessionSummary) -> wire::Session {
    wire::Session {
        head: head(row.head),
        root: row.root.0,
        title: row.title,
        mode: row.mode,
        through: row.through,
        last_turn: row.last_turn,
        state: row.state.map(|state| match state {
            TurnState::Running => wire::TurnState::Running,
            TurnState::Stopping => wire::TurnState::Stopping,
            TurnState::Ended(end) => wire::TurnState::Ended(outcome(end)),
        }),
        queued: row.queued,
        last_activity_ms: row.last_activity_ms,
        expired_at_ms: row.expired_at_ms,
        recovery_blocked: row.recovery_blocked,
    }
}

fn outcome(value: log::Outcome) -> wire::Outcome {
    match value {
        log::Outcome::Completed => wire::Outcome::Completed,
        log::Outcome::Cancelled => wire::Outcome::Cancelled,
        log::Outcome::Interrupted => wire::Outcome::Interrupted,
        log::Outcome::Failed(msg) => wire::Outcome::Failed(msg),
        log::Outcome::Faulted(msg) => wire::Outcome::Faulted(msg),
    }
}
