//! No live responder, permit or lease is reconstructed on restart.
//! Decisions are staged against private views before one sync per tree.
use super::{ports::Store, Drivers, Error, Result};
use miumiu_core::{
    decide::{
        decide, return_child, ChangeSet, Command, Completion, Event, Ids, Observation, PendingCall,
        SessionView, Supplied,
    },
    entry::{Execution, Intent, Outcome},
    restart::{on_restart, RestartDecision},
    session::{GateId, SessionId},
};
use mmdb::{CommitCursor, ReadView, StoreError};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) struct Recovery {
    pub cursor: CommitCursor,
    pub fenced: BTreeSet<SessionId>,
}

pub(super) fn recover(store: &dyn Store, drivers: &Drivers) -> Result<Recovery> {
    let db = store.snapshot();
    let mut trees = BTreeMap::<_, Vec<_>>::new();
    for row in db.unfinished() {
        let (root, session) = row?;
        trees.entry(root).or_default().push(session);
    }
    let mut cursor = db.cursor()?;
    let mut fenced = BTreeSet::new();
    for (root, ids) in trees {
        match recover_tree(&db, ids, drivers, store) {
            Ok(next) => cursor = next,
            // A definite refusal leaves this tree unchanged. Keep its claims
            // and reject mutations until reopen. Ambiguous failures and
            // damaged storage still prevent publication of the entire kernel.
            Err(
                error @ (Error::Rejected(_)
                | Error::Store(
                    StoreError::ClaimConflict
                    | StoreError::Stale
                    | StoreError::StaleGate
                    | StoreError::ReceiptConflict
                    | StoreError::Gone
                    | StoreError::Invalid(_),
                )),
            ) => {
                tracing::error!(?root, %error, "tree recovery refused, blocking commands until reopen");
                fenced.insert(root);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(Recovery { cursor, fenced })
}

fn recover_tree(
    db: &ReadView,
    ids: Vec<SessionId>,
    drivers: &Drivers,
    store: &dyn Store,
) -> Result<CommitCursor> {
    let mut batch = vec![];
    let mut pending = ids
        .into_iter()
        .map(|id| Ok((id, db.session(id)?.ok_or(Error::NotFound)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let mut settled = BTreeMap::new();
    while let Some(id) = pending.keys().next().copied() {
        let mut leaf = id;
        // A valid tree is acyclic. Fail closed on a damaged lineage.
        for _ in 0..pending.len() {
            let Some(PendingCall::Child { session, .. }) =
                pending[&leaf].active().and_then(|t| t.pending.front())
            else {
                break;
            };
            if !pending.contains_key(session) {
                break;
            }
            leaf = *session;
        }
        let mut view = pending.remove(&leaf).unwrap();
        recover_session(db, &mut view, &settled, drivers, &mut batch)?;
        settled.insert(leaf, view);
    }
    Ok(store.commit_tree(&batch)?)
}

fn recover_session(
    db: &ReadView,
    view: &mut SessionView,
    settled: &BTreeMap<SessionId, SessionView>,
    drivers: &Drivers,
    batch: &mut Vec<ChangeSet>,
) -> Result<()> {
    let now_ms = drivers.clock.now_ms();
    let env = Supplied {
        now_ms,
        ids: Ids::default(),
    };
    loop {
        let Some(turn) = view.active() else { break };
        let event = match turn.pending.front() {
            None | Some(PendingCall::Proposed { .. }) => break,
            Some(PendingCall::InFlight(intent)) => Event::Tool {
                call: intent.call,
                attempt: intent.attempt,
                completion: interrupted(view, drivers, intent),
            },
            Some(PendingCall::Child { call, session, .. }) => {
                let stored;
                let child = match settled.get(session) {
                    Some(child) => Some(child),
                    None => {
                        stored = db.session(*session)?;
                        stored.as_ref()
                    }
                };
                if let Some(child) = child.filter(|v| v.turn.is_some()) {
                    let change = return_child(view, child, &env)?;
                    view.apply(change.clone())?;
                    batch.push(change);
                    continue;
                }
                Event::ChildEnd {
                    call: *call,
                    session: *session,
                    outcome: Outcome::Interrupted,
                    summary: "Child never started. No child effects.".into(),
                    artifacts: vec![],
                }
            }
        };
        let command = Command::Observed(Observation {
            turn: turn.id,
            event,
        });
        let change = decide(
            view,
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
    let end = decide(view, Command::Recover, &env)?;
    view.apply(end.clone())?;
    batch.push(end);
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
