//! No live responder, permit or lease is reconstructed on restart.
//! Decisions are staged against private views before one sync per tree.
use super::{ports::Store, Drivers, Error, Result};
use miumiu_core::{
    decide::{
        decide, ChangeSet, Command, Completion, Event, Ids, Observation, PendingCall, SessionView,
        Supplied,
    },
    entry::{Execution, Intent, Outcome},
    restart::{on_restart, RestartDecision},
    session::{GateId, SessionId},
};
use mmdb::{CommitCursor, ReadView};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) fn recover(store: &dyn Store, drivers: &Drivers) -> Result<CommitCursor> {
    let db = store.snapshot();
    let mut trees = BTreeMap::<_, Vec<_>>::new();
    for row in db.unfinished() {
        let (root, session) = row?;
        trees.entry(root).or_default().push(session);
    }
    let mut cursor = db.cursor()?;
    for (_, ids) in trees {
        let mut batch = vec![];
        for id in ids {
            recover_session(&db, id, drivers, &mut batch)?;
        }
        cursor = store.commit_tree(&batch)?;
    }
    Ok(cursor)
}

fn recover_session(
    db: &ReadView,
    id: SessionId,
    drivers: &Drivers,
    batch: &mut Vec<ChangeSet>,
) -> Result<()> {
    let mut view = db.session(id)?.ok_or(Error::NotFound)?;
    let now_ms = drivers.clock.now_ms();
    loop {
        let Some(turn) = view.active() else { break };
        let event = match turn.pending.front() {
            None | Some(PendingCall::Proposed { .. }) => break,
            Some(PendingCall::InFlight(intent)) => Event::Tool {
                call: intent.call,
                attempt: intent.attempt,
                completion: interrupted(&view, drivers, intent),
            },
            Some(PendingCall::Child { call, session }) => Event::ChildEnd {
                call: *call,
                session: *session,
                outcome: Outcome::Interrupted,
                summary: "Child interrupted. Check its recorded effects before retrying.".into(),
                artifacts: vec![],
            },
        };
        let command = Command::Observed(Observation {
            turn: turn.id,
            event,
        });
        let change = decide(
            &view,
            command,
            &Supplied {
                now_ms,
                ids: Ids {
                    gate: Some(GateId(Uuid::now_v7())),
                    ..Ids::default()
                },
            },
        )?;
        view.apply(change.clone())?;
        batch.push(change);
    }
    batch.push(decide(
        &view,
        Command::Recover,
        &Supplied {
            now_ms,
            ids: Ids::default(),
        },
    )?);
    Ok(())
}

fn interrupted(view: &SessionView, drivers: &Drivers, intent: &Intent) -> Completion {
    let mut policy = intent.policy.clone();
    // No currently bound ToolHost attests to a receiver guarantee across
    // restart. Never resurrect an expired guarantee from the intent.
    policy.receiver_guarantee = None;
    policy.permitted = policy.execution == Execution::Builtin
        && drivers.tools.snapshot(&view.head.spec).is_ok_and(|tools| {
            tools.iter().any(|tool| {
                tool.definition.name == policy.tool
                    && tool.revision == policy.revision
                    && tool.execution == policy.execution
                    && tool.effect.effect_class == intent.effect
            })
        });
    match on_restart(intent, &policy) {
        RestartDecision::Uncertain => Completion::EffectUnknown,
        RestartDecision::Rerun | RestartDecision::Interrupted => Completion::Interrupted,
    }
}
