use super::*;
use crate::{AgentOption, AgentOptionCategory, EffectClass, MAX_OPTION_ID, MAX_OPTION_TEXT};
use serde_json::json;
use uuid::Uuid;

fn env() -> Supplied {
    Supplied {
        now_ms: 42,
        ids: Ids {
            gate: Some(GateId(Uuid::from_u128(10))),
            child: Some(SessionId(Uuid::from_u128(20))),
            effect: None,
        },
    }
}

fn input(id: u128, when_busy: WhenBusy) -> Submission {
    Submission {
        receipt: ReceiptId(Uuid::from_u128(id)),
        author: Author::Owner,
        parts: vec![Part::Text(format!("input {id}"))],
        reply_to: None,
        self_contained: false,
        when_busy,
        budget: Budget::default(),
    }
}

fn commit(view: &mut SessionView, cmd: Command) {
    let change = decide(view, cmd, &env()).unwrap();
    view.apply(change).unwrap();
}

fn started() -> SessionView {
    let mut view = SessionView::new(test_head().record().clone());
    commit(&mut view, Command::Submit(input(1, WhenBusy::Reject)));
    view
}

fn event(event: Event) -> Command {
    Command::Observed(Observation { turn: 1, event })
}
fn finish(outcome: Outcome) -> Command {
    event(Event::Finish(outcome, Usage::default()))
}
fn reserve() -> Command {
    event(Event::ReserveModel { metered: true })
}
fn call(id: u128) -> CallId {
    CallId(Uuid::from_u128(id))
}

fn propose(view: &mut SessionView, ids: &[u128]) {
    commit(view, reserve());
    let items = ids
        .iter()
        .map(|&id| ModelItem::ToolCall {
            call: call(id),
            id: id.to_string(),
            call_id: None,
            name: "a".into(),
            arguments: json!({"id":id}),
        })
        .collect();
    commit(
        view,
        event(Event::Model {
            id: None,
            items,
            usage: Usage::default(),
        }),
    );
}

fn intent(id: u128) -> Intent {
    Intent {
        call: call(id),
        attempt: 1,
        effect: EffectClass::NonIdempotentWrite,
        key: None,
        claim: Some(ResourceClaim::Workspace("/project".into())),
        policy: ToolPolicy {
            execution: Execution::Shell,
            tool: "a".into(),
            args_digest: args_digest(&json!({"id":id})),
            target: "/project".into(),
            revision: "rev".into(),
            boundary: [0; 32],
            permitted: true,
            receiver_guarantee: None,
        },
    }
}

fn tool(id: u128, completion: Completion) -> Command {
    event(Event::Tool {
        call: call(id),
        attempt: 1,
        completion,
    })
}

#[test]
fn decisions_have_no_side_effect_and_stale_commits_cannot_advance_the_view() {
    let head = test_head();
    let open = ChangeSet::open(&head);
    assert_eq!(open.head.as_ref(), Some(head.record()));
    assert_eq!(open.blobs.len(), 3);
    let mut view = SessionView::new(open.head.unwrap());
    let cmd = || Command::Submit(input(1, WhenBusy::Reject));
    let change = decide(&view, cmd(), &env()).unwrap();
    assert_eq!(decide(&view, cmd(), &env()).unwrap(), change);
    assert!(view.window.is_empty() && view.active().is_none());
    view.apply(change.clone()).unwrap();
    assert_eq!(view.apply(change), Err(Rejection::Stale));
    assert_eq!((view.state.seq, view.window[0].at_ms), (1, 42));
    let replay = decide(&view, cmd(), &env()).unwrap();
    assert_eq!(replay.replay.unwrap().status, ReceiptStatus::Accepted(1));
    let saved = view.clone();
    view.apply(replay).unwrap();
    assert_eq!(view, saved);
}

#[test]
fn receipt_identity_includes_frozen_media_anchor_mode_and_expert_and_honors_tombstones() {
    let mut view = started();
    let sub = input(1, WhenBusy::Reject);
    let mut changed = sub.clone();
    changed.parts.push(Part::Media {
        mime: "image/png".into(),
        blob: BlobRef::of(b"x"),
    });
    assert_eq!(
        decide(&view, Command::Submit(changed.clone()), &env()),
        Err(Rejection::Conflict)
    );
    let digest = changed.digest(&view.head.spec);
    changed.parts[1] = Part::Media {
        mime: "image/png".into(),
        blob: BlobRef::of(b"y"),
    };
    assert_ne!(digest, changed.digest(&view.head.spec));
    changed = sub.clone();
    changed.reply_to = Some(1);
    assert_eq!(
        decide(&view, Command::Submit(changed), &env()),
        Err(Rejection::Conflict)
    );
    let mut spec = view.head.spec.clone();
    spec.mode_ceiling.interaction = crate::permission::InteractionMode::Plan;
    assert_ne!(sub.digest(&spec), sub.digest(&view.head.spec));
    spec = view.head.spec.clone();
    spec.agent = AgentRef::External {
        profile: "other".into(),
    };
    assert_ne!(sub.digest(&spec), sub.digest(&view.head.spec));
    view.receipts.get_mut(&sub.receipt).unwrap().status = ReceiptStatus::Tombstone;
    assert_eq!(
        decide(&view, Command::Submit(sub), &env()),
        Err(Rejection::Gone)
    );
}

#[test]
fn steers_are_consumed_in_order_without_starting_or_losing_followups() {
    let mut view = started();
    assert_eq!(
        decide(&view, Command::Submit(input(2, WhenBusy::Reject)), &env()),
        Err(Rejection::Busy)
    );
    for (id, when) in [
        (2, WhenBusy::Queue),
        (3, WhenBusy::Steer),
        (4, WhenBusy::Queue),
        (5, WhenBusy::Steer),
    ] {
        commit(&mut view, Command::Submit(input(id, when)));
    }
    let fourth = input(4, WhenBusy::Queue);
    commit(&mut view, Command::Withdraw(fourth.receipt));
    assert_eq!(
        decide(&view, Command::Submit(fourth), &env())
            .unwrap()
            .replay
            .unwrap()
            .status,
        ReceiptStatus::Withdrawn
    );
    commit(&mut view, Command::Consume);
    commit(&mut view, Command::Consume);
    assert_eq!(
        decide(&view, Command::Consume, &env()),
        Err(Rejection::NotPending)
    );
    commit(&mut view, finish(Outcome::Completed));
    commit(&mut view, Command::Consume);
    let inputs: Vec<_> = view
        .window
        .iter()
        .filter_map(|r| match r.entry {
            Entry::Input { receipt, .. } => Some((r.turn, receipt.0.as_u128())),
            _ => None,
        })
        .collect();
    assert_eq!(inputs, [(1, 1), (1, 3), (1, 5), (2, 2)]);
    assert_eq!(
        decide(&view, event(Event::Draft("late".into())), &env()),
        Err(Rejection::Stale)
    );
}

#[test]
fn gate_cas_accepts_one_compatible_answer_and_denial_blocks_dispatch() {
    let mut view = started();
    propose(&mut view, &[1]);
    let id = env().ids.gate.unwrap();
    commit(
        &mut view,
        event(Event::Gate(Ask::Approval {
            request: None,
            call: call(1),
            description: "command".into(),
            subject: None,
        })),
    );
    assert_eq!(
        decide(&view, event(Event::Intent(intent(1))), &env()),
        Err(Rejection::Denied)
    );
    assert_eq!(
        decide(&view, Command::Answer(id, 2, Answer::Accept), &env()),
        Err(Rejection::StaleGate)
    );
    for bad in [
        Answer::AcceptForSession,
        Answer::DeclineWithReason(String::new()),
        Answer::DeclineWithReason("  \t".into()),
        Answer::Text("x".into()),
        Answer::Interrupted,
    ] {
        assert_eq!(
            decide(&view, Command::Answer(id, 1, bad), &env()),
            Err(Rejection::InvalidAnswer)
        );
    }
    let reason = Answer::DeclineWithReason("read only".into());
    let mut question = started();
    commit(
        &mut question,
        event(Event::Gate(Ask::Question {
            text: "why?".into(),
        })),
    );
    assert_eq!(
        decide(&question, Command::Answer(id, 1, reason.clone()), &env()),
        Err(Rejection::InvalidAnswer)
    );
    let mut declined = view.clone();
    commit(&mut declined, Command::Answer(id, 1, reason.clone()));
    assert!(
        matches!(&declined.window.last().unwrap().entry, Entry::Verdict { by: Actor::Owner, answer, .. } if *answer == reason)
    );
    let loser = decide(&view, Command::Answer(id, 1, Answer::Accept), &env()).unwrap();
    commit(&mut view, Command::Answer(id, 1, Answer::Decline));
    assert_eq!(view.apply(loser), Err(Rejection::Stale));
    assert_eq!(
        decide(&view, Command::Answer(id, 1, Answer::Accept), &env()),
        Err(Rejection::StaleGate)
    );
    assert_eq!(
        decide(&view, event(Event::Intent(intent(1))), &env()),
        Err(Rejection::Denied)
    );
    assert_eq!(view.gates[&id].answer, Some(Answer::Decline));
}

#[test]
fn stop_rejects_late_drafts_and_closes_approval_and_unstarted_calls_with_the_turn() {
    let mut view = started();
    propose(&mut view, &[1]);
    commit(
        &mut view,
        event(Event::Gate(Ask::Approval {
            request: None,
            call: call(1),
            description: "change".into(),
            subject: Some([0; 32]),
        })),
    );
    commit(&mut view, Command::Stop);
    assert_eq!(
        decide(&view, event(Event::Draft("late".into())), &env()),
        Err(Rejection::NotRunning)
    );
    assert_eq!(
        decide(&view, finish(Outcome::Completed), &env()),
        Err(Rejection::NotRunning)
    );
    let end = decide(&view, finish(Outcome::Cancelled), &env()).unwrap();
    assert!(matches!(
        &end.entries[..],
        [
            Record {
                entry: Entry::Outcome {
                    result: ToolResult::Interrupted,
                    ..
                },
                ..
            },
            Record {
                entry: Entry::Verdict {
                    answer: Answer::Interrupted,
                    by: Actor::Kernel,
                    ..
                },
                ..
            },
            Record {
                entry: Entry::TurnEnd {
                    outcome: Outcome::Cancelled,
                    ..
                },
                ..
            },
        ]
    ));
    assert!(end.entries.iter().all(|r| r.entry.requires_sync()));
    view.apply(end).unwrap();
    assert!(view.active().is_none());
}

#[test]
fn ordered_outcomes_require_committed_matching_intents_and_block_the_next_generation() {
    let mut view = started();
    propose(&mut view, &[1, 2]);
    assert_eq!(
        decide(&view, tool(1, Completion::Ok("premature".into())), &env()),
        Err(Rejection::CallMismatch)
    );
    let mut wrong = intent(1);
    wrong.policy.args_digest = [1; 32];
    assert_eq!(
        decide(&view, event(Event::Intent(wrong)), &env()),
        Err(Rejection::CallMismatch)
    );
    for id in [1, 2] {
        commit(&mut view, event(Event::Intent(intent(id))));
    }
    assert_eq!(
        decide(&view, tool(2, Completion::Ok("early".into())), &env()),
        Err(Rejection::CallMismatch)
    );
    let text = "漢".repeat(4096);
    let first = decide(&view, tool(1, Completion::Err(text.clone())), &env()).unwrap();
    assert_eq!(first.blobs[&BlobRef::of(text.as_bytes())], text.as_bytes());
    assert!(!serde_json::to_string(&first.entries)
        .unwrap()
        .contains(&text));
    view.apply(first).unwrap();
    assert_eq!(decide(&view, reserve(), &env()), Err(Rejection::Busy));
    assert_eq!(
        decide(&view, finish(Outcome::Interrupted), &env()),
        Err(Rejection::Busy)
    );
    commit(&mut view, tool(2, Completion::Ok("ok".into())));
    commit(&mut view, reserve());
    assert_eq!(decide(&view, reserve(), &env()), Err(Rejection::Busy));
}

#[test]
fn uncertain_effect_and_gate_are_atomic_and_require_evidence_even_after_turn_end() {
    let mut view = started();
    propose(&mut view, &[1]);
    let key = EffectKey(Uuid::from_u128(100));
    let mut supplied = env();
    supplied.ids.effect = Some(key);
    let start = decide(&view, event(Event::Intent(intent(1))), &supplied).unwrap();
    assert!(matches!(&start.entries[0].entry, Entry::Intent(i) if i.key == Some(key)));
    view.apply(start).unwrap();
    supplied.ids.gate = None;
    assert_eq!(
        decide(&view, tool(1, Completion::EffectUnknown), &supplied),
        Err(Rejection::MissingId)
    );
    let uncertain = decide(&view, tool(1, Completion::EffectUnknown), &env()).unwrap();
    assert_eq!(uncertain.entries.len(), 2);
    view.apply(uncertain).unwrap();
    commit(&mut view, finish(Outcome::Interrupted));
    let gate = env().ids.gate.unwrap();
    assert!(view.turn.as_ref().unwrap().claims.is_empty());
    assert!(
        matches!(&view.gates[&gate].ask, Ask::ConfirmEffect {claim,..} if Some(claim) == intent(1).claim.as_ref())
    );
    commit(&mut view, Command::Submit(input(2, WhenBusy::Queue)));
    assert_eq!(view.active().unwrap().id, 2);
    assert_eq!(
        decide(
            &view,
            Command::Resolve(gate, String::new(), Resolution::Applied),
            &env()
        ),
        Err(Rejection::InvalidAnswer)
    );
    commit(
        &mut view,
        Command::Resolve(gate, "inspected".into(), Resolution::AbandonedWithRisk),
    );
    assert_eq!(
        decide(
            &view,
            Command::Resolve(gate, "again".into(), Resolution::Absent),
            &env()
        ),
        Err(Rejection::StaleGate)
    );
    assert!(matches!(
        view.gates[&gate].answer,
        Some(Answer::Resolved {
            resolution: Resolution::AbandonedWithRisk,
            ..
        })
    ));
}

#[test]
fn child_brief_is_stored_before_only_the_expected_child_can_complete() {
    let mut view = started();
    propose(&mut view, &[1]);
    commit(&mut view, event(Event::Intent(intent(1))));
    let child = decide(
        &view,
        event(Event::Child {
            call: call(1),
            brief: "task".into(),
        }),
        &env(),
    )
    .unwrap();
    assert_eq!(child.blobs[&BlobRef::of(b"task")], b"task");
    view.apply(child).unwrap();
    let end = |session| {
        event(Event::ChildEnd {
            call: call(1),
            session,
            outcome: Outcome::Completed,
            summary: "done".into(),
            artifacts: vec![],
        })
    };
    assert_eq!(
        decide(&view, end(view.head.spec.id), &env()),
        Err(Rejection::CallMismatch)
    );
    commit(&mut view, end(env().ids.child.unwrap()));
    assert!(view.active().unwrap().pending.is_empty());
}

#[test]
fn uncertain_writes_block_only_overlapping_claims_until_review() {
    let mut view = started();
    commit(
        &mut view,
        event(Event::Gate(Ask::ConfirmEffect {
            call: call(9),
            claim: ResourceClaim::Workspace("/project/sub".into()),
        })),
    );
    propose(&mut view, &[1]);
    for claim in [
        None,
        Some(ResourceClaim::Workspace("/project".into())),
        Some(ResourceClaim::Workspace("/project/sub/file".into())),
    ] {
        let mut write = intent(1);
        write.claim = claim;
        assert_eq!(
            decide(&view, event(Event::Intent(write)), &env()),
            Err(Rejection::Denied)
        );
    }
    let mut sibling = intent(1);
    sibling.claim = Some(ResourceClaim::Workspace("/project/sub-other".into()));
    assert!(decide(&view, event(Event::Intent(sibling)), &env()).is_ok());
    commit(
        &mut view,
        Command::Resolve(
            env().ids.gate.unwrap(),
            "verified".into(),
            Resolution::Applied,
        ),
    );
    commit(&mut view, event(Event::Intent(intent(1))));
}

#[test]
fn a_generation_must_reserve_budget_and_an_acp_dispatch_needs_a_key() {
    let mut view = SessionView::new(test_head().record().clone());
    let mut sub = input(1, WhenBusy::Queue);
    sub.budget.calls = Some(1);
    commit(&mut view, Command::Submit(sub));
    propose(&mut view, &[]);
    assert_eq!(decide(&view, reserve(), &env()), Err(Rejection::Exhausted));
    let mut acp = intent(1);
    acp.policy.execution = Execution::AcpWritable;
    let mut external = started();
    external.head.spec.agent = AgentRef::External {
        profile: "peer".into(),
    };
    assert_eq!(
        decide(&external, event(Event::Intent(acp.clone())), &env()),
        Err(Rejection::MissingId)
    );
    let mut supplied = env();
    supplied.ids.effect = Some(EffectKey(Uuid::from_u128(101)));
    let change = decide(&external, event(Event::Intent(acp)), &supplied).unwrap();
    assert!(matches!(&change.entries[0].entry, Entry::Intent(i) if i.key == supplied.ids.effect));
}

#[test]
fn restart_withdraws_queue_closes_approval_and_faults_only_after_five() {
    for prior in [4, 5] {
        let mut view = started();
        propose(&mut view, &[21, 22]);
        commit(
            &mut view,
            event(Event::Gate(Ask::Approval {
                request: None,
                call: call(21),
                description: "write".into(),
                subject: None,
            })),
        );
        commit(&mut view, Command::Submit(input(2, WhenBusy::Queue)));
        let turn = view.turn.as_mut().unwrap();
        turn.draft = "uncommitted".into();
        turn.restarts = prior;
        commit(&mut view, Command::Recover);
        let turn = view.turn.as_ref().unwrap();
        assert_eq!(turn.restarts, prior + 1);
        assert!(turn.draft.is_empty() && turn.pending.is_empty());
        assert_eq!(
            view.gates[&env().ids.gate.unwrap()].answer,
            Some(Answer::Interrupted)
        );
        assert!(view.state.queue.is_empty());
        assert_eq!(
            view.receipts[&ReceiptId(Uuid::from_u128(2))].status,
            ReceiptStatus::Withdrawn
        );
        assert!(view
            .window
            .iter()
            .any(|r| matches!(r.entry, Entry::WithdrawnOnRestart { .. })));
        assert_eq!(
            view.window
                .iter()
                .filter(|r| matches!(
                    r.entry,
                    Entry::Outcome {
                        attempt: 0,
                        result: ToolResult::Interrupted,
                        ..
                    }
                ))
                .count(),
            2
        );
        let Entry::TurnEnd { outcome, usage } = &view.window.last().unwrap().entry else {
            panic!()
        };
        assert_eq!(usage.total_tokens, None);
        if prior == 5 {
            assert!(matches!(outcome, Outcome::Faulted(_)));
        } else {
            assert_eq!(*outcome, Outcome::Interrupted);
        }
    }
}

#[test]
fn external_insertion_is_distinct_from_dispatch_and_from_a_finished_answer() {
    use crate::brief::Disclosure;
    let mut view = started();
    view.head.spec.agent = AgentRef::External {
        profile: "peer".into(),
    };
    let mut request = intent(1);
    request.policy.execution = Execution::AcpWritable;
    request.key = Some(EffectKey(Uuid::from_u128(2)));
    let package = BlobRef::of(b"brief");
    let prepare = |intent| {
        event(Event::ExternalPrompt {
            intent,
            input: Disclosure {
                prompt: "brief".into(),
                through: 1,
            },
            visibility: 0,
        })
    };
    assert_eq!(
        decide(&view, prepare(request.clone()), &env()),
        Err(Rejection::InvalidInput)
    );
    request.policy.args_digest = package.0;
    let change = decide(&view, prepare(request), &env()).unwrap();
    assert_eq!(change.blobs[&package], b"brief");
    view.apply(change).unwrap();
    let end = || {
        event(Event::ExternalEnd(
            ExternalResult::Answered("answer".into()),
            Usage::default(),
        ))
    };
    assert_eq!(decide(&view, end(), &env()), Err(Rejection::CallMismatch));
    let accept = || {
        event(Event::External(ExternalUpdate::Accepted {
            message_id: "message".into(),
        }))
    };
    commit(&mut view, accept());
    assert_eq!(
        decide(&view, accept(), &env()),
        Err(Rejection::CallMismatch)
    );
    commit(&mut view, end());
    assert!(matches!(
        view.window.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
}

#[test]
fn absent_fences_overlapping_retries_across_argument_and_epoch_changes() {
    let mut view = started();
    propose(&mut view, &[1, 2]);
    let mut retry = intent(2);
    retry.policy.boundary = [7; 32];
    assert_eq!(
        view.approval(&view, &retry, crate::permission::Gate::Ask),
        Ok(Approval::Ask {
            subject: retry.policy.subject(),
            reason: ApprovalReason::Policy
        })
    );
    view.state.grants.insert(retry.policy.subject());
    commit(&mut view, event(Event::Intent(intent(1))));
    commit(&mut view, tool(1, Completion::EffectUnknown));
    commit(
        &mut view,
        Command::Resolve(
            env().ids.gate.unwrap(),
            "no write".into(),
            Resolution::Absent,
        ),
    );
    retry.claim = Some(ResourceClaim::Workspace("/other".into()));
    assert!(decide(&view, event(Event::Intent(retry.clone())), &env()).is_ok());
    retry.claim = Some(ResourceClaim::Workspace("/project/sub".into()));
    assert!(matches!(
        view.approval(&view, &retry, crate::permission::Gate::Allow),
        Ok(Approval::Ask {
            reason: ApprovalReason::Reapproval,
            ..
        })
    ));
    assert_eq!(
        decide(&view, event(Event::Intent(retry.clone())), &env()),
        Err(Rejection::Denied)
    );
    retry.claim = None;
    assert_eq!(
        decide(&view, event(Event::Intent(retry.clone())), &env()),
        Err(Rejection::Denied)
    );
    retry.policy.execution = Execution::Builtin;
    retry.effect = EffectClass::ReadOnly;
    assert!(decide(&view, event(Event::Intent(retry)), &env()).is_ok());
}

fn external_chat() -> SessionView {
    let mut view = SessionView::new(test_head().record().clone());
    view.head.spec.agent = AgentRef::External {
        profile: "peer".into(),
    };
    view
}

fn set_option(option: &str, value: Option<AgentOptionValue>) -> Command {
    Command::SetAgentOption {
        option: option.into(),
        value,
    }
}

#[test]
fn set_agent_option_persists_on_an_external_chat_idle_running_or_queued() {
    let mut view = external_chat();
    let head = view.head.clone();
    for (id, model) in [(0, "small"), (1, "medium"), (2, "large")] {
        if id != 0 {
            commit(&mut view, Command::Submit(input(id, WhenBusy::Queue)));
        }
        let choice = AgentOptionValue::Choice(model.into());
        let change = decide(&view, set_option("model", Some(choice.clone())), &env()).unwrap();
        assert!(change.entries.is_empty());
        assert_eq!(change.turn, view.turn);
        assert_eq!(change.state.queue, view.state.queue);
        view.apply(change).unwrap();
        assert_eq!(view.state.agent_options["model"], choice);
        assert_eq!(view.head, head);
    }
    assert_eq!(view.state.queue.len(), 1);
    assert_eq!(view.state.seq, 1);
}

#[test]
fn set_agent_option_is_invalid_on_builtin_and_denied_on_children() {
    let cmd = || set_option("ultracode", Some(AgentOptionValue::Toggle(true)));
    let builtin = started();
    assert_eq!(
        decide(&builtin, cmd(), &env()),
        Err(Rejection::InvalidInput)
    );
    let mut child = external_chat();
    child.head.spec.kind = SessionKind::Child {
        parent: builtin.head.spec.id,
        call: call(1),
    };
    assert_eq!(
        decide_in_tree(&child, &builtin, cmd(), &env()),
        Err(Rejection::Denied)
    );
}

#[test]
fn clearing_an_agent_option_removes_it() {
    let mut view = external_chat();
    commit(
        &mut view,
        set_option("ultracode", Some(AgentOptionValue::Toggle(false))),
    );
    assert_eq!(
        view.state.agent_options["ultracode"],
        AgentOptionValue::Toggle(false)
    );
    commit(&mut view, set_option("ultracode", None));
    assert!(view.state.agent_options.is_empty());
    assert!(view.window.is_empty());
}

#[test]
fn invalid_agent_option_ids_and_values_are_rejected() {
    let view = external_chat();
    for id in ["", "  ", "id\n", &"x".repeat(MAX_OPTION_ID + 1)] {
        assert_eq!(
            decide(&view, set_option(id, None), &env()),
            Err(Rejection::InvalidInput)
        );
    }
    for choice in ["", "  ", "x\0", &"x".repeat(MAX_OPTION_TEXT + 1)] {
        let cmd = set_option("model", Some(AgentOptionValue::Choice(choice.into())));
        assert_eq!(decide(&view, cmd, &env()), Err(Rejection::InvalidInput));
    }
    let max = AgentOptionValue::Choice("x".repeat(MAX_OPTION_TEXT));
    assert!(decide(
        &view,
        set_option(&"x".repeat(MAX_OPTION_ID), Some(max)),
        &env()
    )
    .is_ok());
}

#[test]
fn config_options_update_is_recorded_after_acceptance() {
    let mut view = external_chat();
    commit(&mut view, Command::Submit(input(1, WhenBusy::Reject)));
    let mut request = intent(1);
    request.policy.execution = Execution::AcpWritable;
    request.policy.args_digest = BlobRef::of(b"brief").0;
    request.key = Some(EffectKey(Uuid::from_u128(2)));
    commit(
        &mut view,
        event(Event::ExternalPrompt {
            intent: request,
            input: crate::brief::Disclosure {
                prompt: "brief".into(),
                through: 1,
            },
            visibility: 0,
        }),
    );
    commit(
        &mut view,
        event(Event::External(ExternalUpdate::Accepted {
            message_id: "message".into(),
        })),
    );
    let update = ExternalUpdate::ConfigOptions {
        options: vec![AgentOption {
            id: "ultracode".into(),
            name: "Ultracode".into(),
            category: AgentOptionCategory::Other,
            value: AgentOptionValue::Toggle(true),
            choices: vec![],
        }],
    };
    commit(&mut view, event(Event::External(update.clone())));
    assert_eq!(
        view.window.last().unwrap().entry,
        Entry::External {
            call: call(1),
            update
        }
    );
    assert!(view.state.agent_options.is_empty());
}

#[test]
fn v10_session_state_without_agent_options_reads_empty() {
    let mut json = serde_json::to_value(SessionState::default()).unwrap();
    json.as_object_mut()
        .unwrap()
        .remove("agent_options")
        .unwrap();
    let state: SessionState = serde_json::from_value(json).unwrap();
    assert!(state.agent_options.is_empty());
}

#[test]
fn mode_changes_are_owner_only_idle_and_bounded_and_bind_receipts() {
    let mut view = started();
    let ceiling = view.head.spec.mode_ceiling;
    let plan = EffectiveMode {
        interaction: crate::permission::InteractionMode::Plan,
        ..ceiling
    };
    assert_eq!(
        decide(&view, Command::ChangeMode(plan), &env()),
        Err(Rejection::Busy)
    );
    assert_eq!(
        decide(
            &view,
            event(Event::Context(ContextKind::ModeChanged, "invented".into())),
            &env()
        ),
        Err(Rejection::Denied)
    );
    commit(&mut view, finish(Outcome::Completed));
    view.state.grants.insert([11; 32]);
    commit(&mut view, Command::ChangeMode(plan));
    assert!(view.state.grants.is_empty());
    assert_eq!(view.mode(), plan);
    assert_eq!(view.head.spec.mode_ceiling, ceiling);
    assert_eq!(
        SessionState::mode_at(view.head.spec.epoch, &view.window),
        Ok(Some(plan))
    );
    assert_eq!(
        decide(&view, Command::Submit(input(1, WhenBusy::Reject)), &env()),
        Err(Rejection::Conflict)
    );
    let mut limited = view.head.clone();
    limited.spec.mode_ceiling = plan;
    assert_eq!(
        decide(
            &SessionView::new(limited),
            Command::ChangeMode(ceiling),
            &env()
        ),
        Err(Rejection::NeedsBranch(ceiling))
    );
}

fn approval_gate(view: &mut SessionView, n: u128, subject: Option<Digest>) -> GateId {
    let id = GateId(Uuid::from_u128(n));
    view.gates.insert(
        id,
        GateRecord {
            turn: view.active().unwrap().id,
            revision: 1,
            ask: Ask::Approval {
                request: None,
                call: call(n),
                description: "edit".into(),
                subject,
            },
            answer: None,
        },
    );
    id
}

#[test]
fn session_grant_settles_only_live_matching_approvals_in_owner_first_order() {
    let mut view = started();
    let sibling = intent(1);
    let subject = Some(sibling.policy.subject());
    let other = approval_gate(&mut view, 1, subject);
    let clicked = approval_gate(&mut view, 2, subject);
    approval_gate(&mut view, 3, Some([0; 32]));
    approval_gate(&mut view, 4, None);
    let question = approval_gate(&mut view, 5, subject);
    view.gates.get_mut(&question).unwrap().ask = Ask::Question {
        text: "why?".into(),
    };
    let effect = approval_gate(&mut view, 6, subject);
    view.gates.get_mut(&effect).unwrap().ask = Ask::ConfirmEffect {
        call: call(6),
        claim: ResourceClaim::Workspace("/project".into()),
    };
    let stale = approval_gate(&mut view, 7, subject);
    view.gates.get_mut(&stale).unwrap().turn = 0;
    let closed = approval_gate(&mut view, 8, subject);
    view.gates.get_mut(&closed).unwrap().answer = Some(Answer::Decline);
    let live = view.gates.keys().copied().collect();
    approval_gate(&mut view, 9, subject);
    let mut batch = answer_in_tree(
        &view,
        &view,
        clicked,
        1,
        Answer::AcceptForSession,
        [&view],
        &live,
        &env(),
    )
    .unwrap();
    assert_eq!(batch.len(), 1);
    let change = batch.pop().unwrap();
    assert_eq!(change.gates.len(), 2);
    assert_eq!(change.state.version, view.state.version + 1);
    assert!(matches!(change.entries.as_slice(), [
        Record { entry: Entry::Verdict { gate: a, answer: Answer::AcceptForSession, by: Actor::Owner }, seq: first, .. },
        Record { entry: Entry::Verdict { gate: b, answer: Answer::Accept, by: Actor::Kernel }, seq: second, .. }
    ] if *a == clicked && *b == other && *first == view.state.seq + 1 && *second == first + 1));
    view.apply(change).unwrap();
    assert_eq!(
        view.approval(&view, &sibling, crate::permission::Gate::Ask),
        Ok(Approval::Proceed)
    );
}

#[test]
fn child_grant_updates_each_affected_session_once_and_stays_in_its_tree() {
    let mut root = started();
    let subject = [1; 32];
    let root_gate = approval_gate(&mut root, 1, Some(subject));
    let child = |n, parent, key| {
        let mut view = started();
        view.head.spec.id = SessionId(Uuid::from_u128(n));
        view.head.spec.session_root = parent;
        view.head.spec.kind = SessionKind::Child {
            parent,
            call: call(n),
        };
        let gate = approval_gate(&mut view, n, Some(key));
        (view, gate)
    };
    let id = root.head.spec.id;
    let (a, clicked) = child(2, id, subject);
    let (b, other) = child(3, id, subject);
    let (c, different) = child(4, id, [2; 32]);
    let (foreign, outside) = child(5, SessionId(Uuid::from_u128(10)), subject);
    let (mut stopping, stopped) = child(6, id, subject);
    stopping.turn.as_mut().unwrap().state = TurnState::Stopping;
    let live = BTreeSet::from([root_gate, clicked, other, different, outside, stopped]);
    let tree = [&root, &a, &b, &c, &foreign, &stopping, &b];
    assert_eq!(
        answer_in_tree(
            &foreign,
            &root,
            outside,
            1,
            Answer::AcceptForSession,
            tree,
            &live,
            &env()
        ),
        Err(Rejection::Denied)
    );
    for answer in [
        Answer::Accept,
        Answer::Decline,
        Answer::DeclineWithReason("no".into()),
        Answer::Cancel,
    ] {
        let batch =
            answer_in_tree(&a, &root, clicked, 1, answer.clone(), tree, &live, &env()).unwrap();
        assert_eq!(
            batch,
            [decide(&a, Command::Answer(clicked, 1, answer), &env()).unwrap()]
        );
    }
    let batch = answer_in_tree(
        &a,
        &root,
        clicked,
        1,
        Answer::AcceptForSession,
        tree,
        &live,
        &env(),
    )
    .unwrap();
    assert_eq!(batch.len(), 3);
    assert!(batch[1].state.grants.contains(&subject));
    assert!(!batch[0].state.grants.contains(&subject));
    for (change, (view, gate, answer)) in batch.iter().zip([
        (&a, clicked, Answer::AcceptForSession),
        (&root, root_gate, Answer::Accept),
        (&b, other, Answer::Accept),
    ]) {
        assert_eq!(change.session, view.head.spec.id);
        assert_eq!(change.expected_version, Some(view.state.version));
        assert_eq!(change.entries.len(), 1);
        assert_eq!(change.entries[0].seq, view.state.seq + 1);
        assert_eq!(change.gates[&gate].answer, Some(answer));
    }
}

#[test]
fn legacy_approvals_have_no_details() {
    let legacy =
        serde_json::json!({"Approval":{"call":call(1),"description":"edit","subject":null}});
    assert!(matches!(
        serde_json::from_value::<Ask>(legacy).unwrap(),
        Ask::Approval { request: None, .. }
    ));
}

#[test]
fn approval_body_marks_truncation_preserves_tail_and_respects_utf8() {
    let prefix = "x".repeat(MAX_APPROVAL_BODY_BYTES);
    let tail = "; rm -rf ~";
    let ApprovalBody::Command(text) = ApprovalBody::command(format!("{prefix}好{tail}")) else {
        panic!("expected command body");
    };
    assert!(text.len() <= MAX_APPROVAL_BODY_BYTES);
    assert!(text.contains("truncated"));
    assert!(text.starts_with("xxxx"));
    assert!(text.ends_with(tail));

    let short = "echo 好";
    assert_eq!(ApprovalBody::command(short), ApprovalBody::Command(short.into()));
}
