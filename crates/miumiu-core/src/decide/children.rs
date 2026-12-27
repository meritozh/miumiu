//! The caller waits for exactly one child. No other generation can charge
//! its budget while the child holds the loan.
use super::*;
use crate::budget::attenuate;

/// Ordered changes in a single commit. The parent's Child precedes the
/// child head and first input, even if acknowledgement is lost.
pub fn delegate(
    parent: &SessionView,
    intent: Intent,
    child: &SessionHead,
    brief: String,
    receipt: ReceiptId,
    env: &Supplied,
) -> Result<Vec<ChangeSet>, Rejection> {
    let turn = parent.active().ok_or(Rejection::NotRunning)?;
    let spec = child.spec();
    let source = &parent.head.spec;
    if turn.state != TurnState::Running
        || spec.kind
            != (SessionKind::Child {
                parent: source.id,
                call: intent.call,
            })
        || spec.cwd != source.cwd
        || spec.mode_ceiling.runtime > source.mode_ceiling.runtime
        || spec.mode_ceiling.interaction > source.mode_ceiling.interaction
        || spec.features.ensure_attenuates(&source.features).is_err()
        || env.ids.child != Some(spec.id)
        || !matches!(turn.pending.front(), Some(PendingCall::Proposed { .. }))
    {
        return Err(Rejection::Denied);
    }
    // Preserve the parent's closing generation, even with an unbounded ask.
    let budget = attenuate(
        &turn.budget,
        &Budget {
            calls: turn.budget.calls.map(|left| left.saturating_sub(1)),
            ..Budget::default()
        },
    );
    budget
        .reserve(env.now_ms, matches!(spec.agent, AgentRef::Builtin { .. }))
        .ok_or(Rejection::Exhausted)?;
    let mut decision = Decision {
        view: parent,
        env,
        change: ChangeSet::pending(parent),
    };
    let call = intent.call;
    decision.intent(intent)?;
    decision.child(call, brief.clone())?;
    decision.change.state.version = parent
        .state
        .version
        .checked_add(1)
        .ok_or(Rejection::Overflow)?;
    let open = ChangeSet::open(child);
    let mut begin = decide(
        &SessionView::new(child.record().clone()),
        Command::Submit(Submission {
            receipt,
            author: Author::ChildBrief,
            parts: vec![Part::Text(brief)],
            reply_to: None,
            self_contained: false,
            when_busy: WhenBusy::Reject,
            budget,
        }),
        env,
    )?;
    begin
        .turn
        .as_mut()
        .ok_or(Rejection::NotRunning)?
        .claims
        .clone_from(&turn.claims);
    Ok(vec![decision.change, open, begin])
}

/// Return the unused allocation and the original loans, excluding any
/// resources still quarantined by an unresolved child effect.
pub fn return_child(
    parent: &SessionView,
    child: &SessionView,
    env: &Supplied,
) -> Result<ChangeSet, Rejection> {
    let SessionKind::Child {
        parent: owner,
        call,
    } = child.head.spec.kind
    else {
        return Err(Rejection::CallMismatch);
    };
    if owner != parent.head.spec.id {
        return Err(Rejection::CallMismatch);
    }
    let turn = child.turn.as_ref().ok_or(Rejection::NotRunning)?;
    let TurnState::Ended(outcome) = &turn.state else {
        return Err(Rejection::Busy);
    };
    let uncertain = child
        .gates
        .values()
        .filter_map(|g| match &g.ask {
            Ask::ConfirmEffect { claim, .. } if g.answer.is_none() => Some(claim),
            _ => None,
        })
        .collect::<Vec<_>>();
    let summary = if !uncertain.is_empty() {
        ToolResult::EffectUnknown.text().to_owned()
    } else {
        summary(child, outcome)
    };
    let event = Event::ChildEnd {
        call,
        session: child.head.spec.id,
        outcome: outcome.clone(),
        summary,
        artifacts: vec![],
    };
    let mut change = decide(
        parent,
        Command::Observed(Observation {
            turn: parent.state.last_turn,
            event,
        }),
        env,
    )?;
    let caller = change.turn.as_mut().ok_or(Rejection::NotRunning)?;
    caller
        .claims
        .retain(|resource| !uncertain.iter().any(|claim| resource.overlaps(claim)));
    if let Some(left) = caller.budget.calls {
        caller.budget.calls = Some(left.min(turn.budget.calls.unwrap_or(0).saturating_add(1)));
    }
    if let Some(left) = caller.budget.tokens {
        caller.budget.tokens = Some(left.min(turn.budget.tokens.unwrap_or(0)));
    }
    Ok(change)
}

fn summary(child: &SessionView, outcome: &Outcome) -> String {
    let mut text = match outcome {
        Outcome::Completed if matches!(child.head.spec.agent, AgentRef::External { .. }) => {
            "Unverified external report\n".to_owned()
        }
        Outcome::Completed => String::new(),
        other => format!("Child ended: {other:?}"),
    };
    if let Some(items) = child.window.iter().rev().find_map(|r| match &r.entry {
        Entry::Model { items, .. } => Some(items),
        _ => None,
    }) {
        for item in items {
            if let ModelItem::Text(part) = item {
                text.push_str(part);
            }
        }
    }
    if text.len() > crate::brief::MAX_BYTES {
        text.truncate(text.floor_char_boundary(crate::brief::MAX_BYTES - 3));
        text.push('…');
    }
    text
}
