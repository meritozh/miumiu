//! An ACP agent through the session entry: routed, pumped, settled and
//! projected as every driver is, against a scripted agent on a duplex.
use super::{chat_sessions_over, decide, pending_approval, ChatSessions};
use crate::harness::drivers::acp_peer::{Asking, Prompted, Script, ScriptedConnector};
use crate::harness::{
    ledger::{AttemptEffects, AttemptPhase, ApprovalPhase},
    HarnessSelection,
};
use crate::llm::types::ChatContentPart;
use crate::runtime::{chat_runtime::SessionAgent, conversation::ConversationItemContent, conversation::ConversationStatus};
use acp_core::schema as v2;
use miumiu_contracts::permission::{ApprovalDecision, InteractionMode, RequestKind, RuntimeMode};
use plugin_config::{CustomAgent, AcpModes};
use std::sync::Arc;

/// The driver of `harnesses.agy` with agy's table (D1), starting `agent`.
fn agy(agent: &ScriptedConnector) -> Arc<dyn crate::harness::HarnessDriver> {
    let mode = |id: &str| Some(id.to_owned());
    let entry = CustomAgent {
        command: "agy".into(),
        args: vec!["acp".into()],
        env: Vec::new(),
        model: None,
        modes: AcpModes { plan: mode("plan"), approval_required: mode("default"), auto_accept_edits: mode("default"), auto: mode("auto"), full_access: mode("auto") },
    };
    let sandbox = crate::tools::sandbox::Sandbox::new(std::env::temp_dir(), Default::default()).unwrap();
    Arc::new(crate::harness::AcpDriver::new("agy".into(), entry, Box::new(agent.clone()), sandbox))
}

/// A turn of `session` fixed on agy in plan, asking `asked`, with the
/// session's history disclosed if `disclose_history`.
fn turn_on_agy(session: &SessionAgent, asked: &str, disclose_history: bool) -> crate::runtime::chat_runtime::PreparedChatTurn {
    let mut prepared = session.prepare_turn_with_attachments(asked, vec![ChatContentPart::text(asked)], Vec::new());
    prepared.bind_harness(HarnessSelection { fixed: Some("agy".into()), interaction_mode: Some(InteractionMode::Plan), disclose_history, ..Default::default() });
    prepared
}

/// Runs a turn of `session` fixed on agy at its chat default
/// (auto-accept-edits), asking `asked`, while `beside` runs; whether the
/// turn succeeded, and what `beside` returned.
async fn ask_agy_beside<T>(session: &SessionAgent, asked: &str, beside: impl std::future::Future<Output = T>) -> (anyhow::Result<()>, T) {
    let mut prepared = session.prepare_turn_with_attachments(asked, vec![ChatContentPart::text(asked)], Vec::new());
    prepared.bind_harness(HarnessSelection { fixed: Some("agy".into()), ..Default::default() });
    let turn = Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text(asked)]));
    let (ran, beside) = tokio::time::timeout(std::time::Duration::from_secs(30), async { tokio::join!(turn, beside) }).await.expect("the turn ends");
    (ran.map(drop), beside)
}

/// What the owner decides on the next request that waits for them, once it
/// does; the request as it waited.
async fn decides(f: &ChatSessions, decision: ApprovalDecision) -> crate::harness::ledger::Approval {
    let waiting = tokio::time::timeout(std::time::Duration::from_secs(10), pending_approval(f)).await.expect("the agent's request waits for the owner");
    let (attempt, approval) = waiting;
    assert_eq!(decide(f, &attempt, &approval, decision).await, crate::harness::ledger::ControlStatus::Accepted);
    approval
}

/// The assistant messages of the turn `run` of `session`, and its status.
async fn answered(f: &ChatSessions, session: &str, run: &str) -> (Vec<String>, ConversationStatus) {
    let turn = f.context.runtime.get_conversation_turn(session, run).await.unwrap().unwrap();
    let texts = turn.items.into_iter().filter_map(|item| match item.content {
        ConversationItemContent::AssistantMessage { text } => Some(text),
        _ => None,
    });
    (texts.collect(), turn.status)
}

/// A chat turn fixed on an ACP agent is admitted, previews the agent's text
/// while it streams, settles with the agent's answer projected into the
/// turn, and binds the agent's session. The next turn continues that session
/// without disclosing history: the agent resumes it, and what it
/// replays of the first answer stays out of the second.
#[tokio::test]
async fn an_acp_agent_answers_a_chat_turn_and_continues_its_session() {
    use crate::agent::types::AgentEvent;
    let release = Arc::new(tokio::sync::Notify::new());
    let script = Script {
        replay: vec!["the agent's review"],
        ..Script::answering([Prompted::Held { chunk: "the agent's review", release: release.clone() }, Prompted::Answer {
            chunks: vec!["a second look"],
            stop: acp_core::schema::StopReason::EndTurn,
        }])
    };
    let agent = ScriptedConnector::new(script);
    let f = chat_sessions_over(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())), vec![agy(&agent)]).await;
    let session = f.sessions.try_create_session("acp").await.unwrap();

    let prepared = turn_on_agy(&session, "review this change", false);
    let (first, mut events) = (prepared.run_context().run_id.clone(), prepared.subscribe());
    let previewed = async {
        loop {
            if let AgentEvent::HarnessDraft { draft } = events.recv().await.unwrap() {
                break draft.text;
            }
        }
    };
    let turn = Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text("review this change")]));
    let watched = async {
        let preview = tokio::time::timeout(std::time::Duration::from_secs(10), previewed).await.expect("the host previews the agent's text");
        release.notify_one();
        preview
    };
    let (ran, preview) = tokio::time::timeout(std::time::Duration::from_secs(30), async { tokio::join!(turn, watched) }).await.expect("the turn ends");
    ran.unwrap();
    assert_eq!(preview, "the agent's review");
    assert_eq!(answered(&f, "acp", &first).await, (vec!["the agent's review".to_owned()], ConversationStatus::Completed));
    let attempt = f.harness.ledger().current(&first).unwrap().unwrap();
    assert_eq!((attempt.decision.selected.as_deref(), attempt.phase), (Some("agy"), AttemptPhase::Settled));
    let binding = attempt.native.clone().expect("the agent's session is bound");
    assert_eq!((binding.native_thread_id.as_str(), binding.turn_id.as_str(), binding.storage_id.as_str()), ("session-1", attempt.key.attempt_id.as_str(), ""));

    let prepared = turn_on_agy(&session, "look again", false);
    let second = prepared.run_context().run_id.clone();
    Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text("look again")])).await.unwrap();
    assert_eq!(answered(&f, "acp", &second).await, (vec!["a second look".to_owned()], ConversationStatus::Completed));
    let seen = agent.seen.lock().unwrap();
    assert_eq!((seen.loaded.as_slice(), seen.new_sessions.len()), (["session-1".to_owned()].as_slice(), 1));
    assert!(seen.prompts[0].contains("review this change") && seen.prompts[1].contains("look again"), "{:?}", seen.prompts);
    assert!(!seen.prompts[1].contains("review this change") && !seen.prompts[1].contains("agent's review"));
    let next = f.harness.ledger().current(&second).unwrap().unwrap();
    assert!(next.scope.sources.contains(&attempt.scope.sources[0]));
    assert_eq!(next.scope.context_digest, Some(blake3::hash(seen.prompts[1].as_bytes()).to_hex().to_string()));
}

#[tokio::test]
async fn disclosure_changes_open_fresh_threads_and_continuations_send_only_the_new_task() {
    let agent = ScriptedConnector::new(Script::answering((0..4).map(|_| Prompted::Answer {
        chunks: vec!["prior result"],
        stop: v2::StopReason::EndTurn,
    })));
    let f = chat_sessions_over(Arc::new(crate::llm::providers::mock::MockModel::default()), vec![agy(&agent)]).await;
    let session = f.sessions.try_create_session("policy").await.unwrap();
    for (asked, disclose) in [("private task", false), ("share history", true), ("follow up", true), ("fresh task", false)] {
        let prepared = turn_on_agy(&session, asked, disclose);
        Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text(asked)])).await.unwrap();
    }
    let seen = agent.seen.lock().unwrap();
    assert_eq!(seen.loaded, ["session-2"]);
    assert_eq!(seen.new_sessions.len(), 3);
    assert!(seen.prompts[1].contains("private task"));
    for (index, task) in [(2, "follow up"), (3, "fresh task")] {
        let body: serde_json::Value = serde_json::from_str(&seen.prompts[index]).unwrap();
        assert_eq!(body["task"], task);
        assert_eq!(body["previous_visible_messages"], serde_json::json!([]));
        assert!(body["standing_instructions"].is_null());
    }
}

#[tokio::test]
async fn refused_resume_rebuilds_the_authorized_chat_before_prompting_once() {
    for disclose in [false, true] {
        let agent = ScriptedConnector::new(Script {
            refuses_load: true,
            ..Script::answering(["first answer", "fresh answer"].map(|text| Prompted::Answer {
                chunks: vec![text],
                stop: v2::StopReason::EndTurn,
            }))
        });
        let f = chat_sessions_over(Arc::new(crate::llm::providers::mock::MockModel::default()), vec![agy(&agent)]).await;
        let session = f.sessions.try_create_session("fallback").await.unwrap();
        let first = turn_on_agy(&session, "earlier task", disclose);
        Box::pin(session.run_test_prepared(first, vec![ChatContentPart::text("earlier task")])).await.unwrap();
        let next = turn_on_agy(&session, "next task", disclose);
        let run = next.run_context().run_id.clone();
        Box::pin(session.run_test_prepared(next, vec![ChatContentPart::text("next task")])).await.unwrap();
        assert_eq!(answered(&f, "fallback", &run).await, (vec!["fresh answer".to_owned()], ConversationStatus::Completed));

        let attempt = f.harness.ledger().current(&run).unwrap().unwrap();
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.loaded, ["session-1"]);
        assert_eq!((seen.new_sessions.len(), seen.prompts.len()), (2, 2));
        let prompt = &seen.prompts[1];
        let body: serde_json::Value = serde_json::from_str(prompt).unwrap();
        assert_eq!(body["task"], "next task");
        assert_eq!(prompt.contains("earlier task"), disclose);
        assert_eq!(body["previous_visible_messages"].as_array().unwrap().is_empty(), !disclose);
        assert_eq!(attempt.scope.sources.len() > 1, disclose);
        assert_eq!(attempt.scope.context_digest, Some(blake3::hash(prompt.as_bytes()).to_hex().to_string()));
        assert_eq!(attempt.native.unwrap().native_thread_id, "session-2");
    }
}

#[tokio::test]
async fn a_withdrawn_source_or_changed_mode_prevents_native_continuation() {
    let agent = ScriptedConnector::new(Script::answering((0..4).map(|_| Prompted::Answer {
        chunks: vec!["done"],
        stop: v2::StopReason::EndTurn,
    })));
    let f = chat_sessions_over(Arc::new(crate::llm::providers::mock::MockModel::default()), vec![agy(&agent)]).await;
    let session = f.sessions.try_create_session("withdraw").await.unwrap();
    let first = turn_on_agy(&session, "withdraw this", false);
    let run = first.run_context().run_id.clone();
    Box::pin(session.run_test_prepared(first, vec![ChatContentPart::text("withdraw this")])).await.unwrap();
    let next = turn_on_agy(&session, "continue", false);
    Box::pin(session.run_test_prepared(next, vec![ChatContentPart::text("continue")])).await.unwrap();
    assert!(f.context.runtime.commit_session_undo("withdraw", &run).await.unwrap());
    let fresh = turn_on_agy(&session, "new request", false);
    Box::pin(session.run_test_prepared(fresh, vec![ChatContentPart::text("new request")])).await.unwrap();
    ask_agy_beside(&session, "change mode", async {}).await.0.unwrap();
    let seen = agent.seen.lock().unwrap();
    assert_eq!(seen.loaded, ["session-1"]);
    assert_eq!(seen.new_sessions.len(), 3);
    assert!(!seen.prompts[2].contains("withdraw this"));
}

/// A request the attempt's mode does not decide waits in the attempt's
/// approvals as a file change about its subject (the agent, the kind and a
/// digest of what it asks), and the owner's decision answers it: accepted,
/// once or for the session, the agent is allowed once; declined, refused
/// once. What the owner accepted for the session answers the same request in
/// a later turn without asking. The attempt records the agent's tool calls
/// and every answer.
#[tokio::test]
async fn an_agents_request_waits_for_the_owner_and_the_session_grant_answers_it_again() {
    let agent = ScriptedConnector::new(Script::answering([]));
    let f = chat_sessions_over(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())), vec![agy(&agent)]).await;
    let session = f.sessions.try_create_session("asks").await.unwrap();
    let outside = f._dir.path().canonicalize().unwrap().join("outside.txt");
    for _ in 0..4 {
        agent.then(Prompted::Ask(vec![Asking::about("edit-1", v2::ToolKind::Edit, &[&outside])]));
    }

    let mut asked = Vec::new();
    for decision in [ApprovalDecision::Accept, ApprovalDecision::Decline, ApprovalDecision::AcceptForSession] {
        let (ran, approval) = ask_agy_beside(&session, "edit the note", decides(&f, decision)).await;
        ran.unwrap();
        asked.push(approval);
    }
    let (ran, ()) = ask_agy_beside(&session, "edit the note again", async {}).await;
    ran.unwrap();

    let allowed = v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new("option-1"));
    let rejected = v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new("option-2"));
    assert_eq!(agent.seen.lock().unwrap().permissions, [allowed.clone(), rejected, allowed.clone(), allowed]);
    assert!(asked.iter().all(|approval| approval.kind == RequestKind::FileChange && approval.subject == asked[0].subject), "{asked:?}");
    assert!(asked[0].subject.starts_with("agy:edit:") && asked[0].description.contains("outside.txt"), "{:?}", asked[0]);
    let runs = f.runs.list_runs(8).unwrap();
    let last = f.harness.ledger().current(&runs[0].run_id).unwrap().unwrap();
    assert_eq!((last.decision.selected.as_deref(), last.scope.mode.runtime, last.scope.mode.interaction), (Some("agy"), RuntimeMode::AutoAcceptEdits, InteractionMode::Default));
    assert!(last.approvals.is_empty(), "the session grant answered without asking: {:?}", last.approvals);
    let events = f.harness.ledger().events(&last.key.run_id, 0, 256).unwrap();
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert!(kinds.contains(&"external_tool_call") && kinds.contains(&"external_permission"), "{kinds:?}");
    let granted = events.iter().find(|event| event.kind == "external_permission").unwrap();
    assert_eq!(granted.payload["answer"], "accepted for the session");
    let first = f.harness.ledger().current(&runs[3].run_id).unwrap().unwrap();
    assert_eq!((first.approvals[0].phase, first.approvals[0].decision), (ApprovalPhase::Released, Some(ApprovalDecision::Accept)));
}

/// The owner's acceptance for the session covers the same request again
/// only when the request says what it runs: a command reported only by a
/// generic title, with no input and no path, asks again in the next turn
/// though the agent reuses the call's id, while the same title with the
/// command as its input is answered by the grant.
#[tokio::test]
async fn a_session_grant_covers_no_command_that_does_not_say_what_it_runs() {
    let agent = ScriptedConnector::new(Script::answering([]));
    let f = chat_sessions_over(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())), vec![agy(&agent)]).await;
    let session = f.sessions.try_create_session("commands").await.unwrap();
    let command = |input: Option<serde_json::Value>| {
        let fields = v2::ToolCallUpdate::new("run-1").kind(v2::ToolKind::Execute).title("Run command".to_owned()).raw_input(input);
        Asking { before: Vec::new(), request: fields.into(), options: crate::harness::drivers::acp_peer::every_option(), after: Vec::new() }
    };
    for input in [None, None, Some(serde_json::json!({})), Some(serde_json::json!({"command": "ls"})), Some(serde_json::json!({"command": "ls"}))] {
        agent.then(Prompted::Ask(vec![command(input)]));
    }

    let mut asked = Vec::new();
    for decision in [ApprovalDecision::AcceptForSession, ApprovalDecision::Decline, ApprovalDecision::AcceptForSession, ApprovalDecision::AcceptForSession] {
        let (ran, approval) = ask_agy_beside(&session, "run it", decides(&f, decision)).await;
        ran.unwrap();
        asked.push(approval);
    }
    let (ran, ()) = ask_agy_beside(&session, "run it again", async {}).await;
    ran.unwrap();

    let allowed = v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new("option-1"));
    let rejected = v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new("option-2"));
    assert_eq!(agent.seen.lock().unwrap().permissions, [allowed.clone(), rejected, allowed.clone(), allowed.clone(), allowed]);
    assert!(asked.iter().all(|approval| approval.kind == RequestKind::Command && approval.subject.starts_with("agy:execute:")), "{asked:?}");
    assert!(asked[0].subject != asked[1].subject && asked[1].subject != asked[2].subject, "{asked:?}");
    let last = f.harness.ledger().current(&f.runs.list_runs(1).unwrap()[0].run_id).unwrap().unwrap();
    assert!(last.approvals.is_empty(), "the grant for the named command answered without asking: {:?}", last.approvals);
}

/// Handing a turn off from an agent that ran at a mode that lets it change
/// things tells the successor that its effects are unknown, with what the
/// agent reported of them: the request the owner let it make and its tool
/// calls that may have changed something, not its reads.
#[tokio::test]
async fn a_handoff_from_a_writing_acp_attempt_tells_the_successor_its_effects_are_unknown() {
    use crate::harness::ledger::{ControlAction, ControlStatus};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let agent = ScriptedConnector::new(Script::answering([]));
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("the builtin's answer"), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions_over(Arc::new(model.clone()), vec![agy(&agent)]).await;
    let session = f.sessions.try_create_session("handed").await.unwrap();
    let dir = f._dir.path().canonicalize().unwrap();
    let (outside, also) = (dir.join("outside.txt"), dir.join("also-outside.txt"));
    agent.then(Prompted::Ask(vec![
        Asking::about("read-1", v2::ToolKind::Read, &[&outside]),
        Asking::about("edit-1", v2::ToolKind::Edit, &[&outside]),
        Asking::about("edit-2", v2::ToolKind::Edit, &[&also]),
    ]));
    let hand_off = async {
        decides(&f, ApprovalDecision::Accept).await;
        let (attempt, waiting) = tokio::time::timeout(std::time::Duration::from_secs(10), pending_approval(&f)).await.expect("the second edit waits for the owner");
        assert!(waiting.description.contains("edit-2"), "{waiting:?}");
        let action = ControlAction::Handoff { profile_id: "builtin".into(), reason: "the owner moved the edit to the builtin".into() };
        let receipt = f.harness.control(&attempt.key, &super::control(&attempt, "hand-to-builtin", action)).await.unwrap();
        assert_eq!(receipt.status, ControlStatus::Accepted);
    };
    let (ran, ()) = ask_agy_beside(&session, "edit the notes", hand_off).await;
    ran.unwrap();

    let run = f.runs.list_runs(1).unwrap().remove(0);
    let last = f.harness.ledger().current(&run.run_id).unwrap().unwrap();
    let first = f.harness.ledger().attempt(last.previous.as_ref().unwrap()).unwrap().unwrap();
    assert_eq!((first.decision.selected.as_deref(), first.scope.restart.effects), (Some("agy"), AttemptEffects::MayWrite));
    assert_eq!((last.decision.selected.as_deref(), last.phase), (Some("builtin"), AttemptPhase::Settled));
    let sent = serde_json::to_string(&model.requests()).unwrap();
    assert!(sent.contains("unknown: the previous attempt ran outside the daemon"), "{sent}");
    assert!(sent.contains("approved_requests") && sent.contains("Edit edit-1 · edit"), "{sent}");
    assert!(sent.contains("Edit edit-2") && !sent.contains("Read read-1"), "{sent}");
}

/// The owner cancelling a request cancels its attempt: the request is
/// answered `Cancelled`, the agent's turn is cancelled, and the attempt and
/// its turn end cancelled.
#[tokio::test]
async fn the_owner_cancelling_a_request_cancels_the_agents_turn() {
    let agent = ScriptedConnector::new(Script::answering([]));
    let f = chat_sessions_over(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())), vec![agy(&agent)]).await;
    let session = f.sessions.try_create_session("cancels").await.unwrap();
    let outside = f._dir.path().canonicalize().unwrap().join("outside.txt");
    agent.then(Prompted::Ask(vec![Asking::about("edit-1", v2::ToolKind::Edit, &[&outside])]));
    let (ran, _) = ask_agy_beside(&session, "edit the note", decides(&f, ApprovalDecision::Cancel)).await;
    assert!(ran.is_err());
    let seen = agent.seen.lock().unwrap();
    assert_eq!((seen.permissions.as_slice(), seen.cancels), ([v2::RequestPermissionOutcome::Cancelled(v2::CancelledPermissionOutcome::new())].as_slice(), 1));
    let run = f.runs.list_runs(1).unwrap().remove(0);
    let attempt = f.harness.ledger().current(&run.run_id).unwrap().unwrap();
    assert_eq!(attempt.phase, AttemptPhase::Cancelled);
}

/// An agent that widens its mode during a plan attempt may have changed
/// something (R24): in the same write that leaves the attempt for
/// reconciliation, it counts as able to write, so the restart that follows
/// leaves it for the owner rather than ending it as a plan attempt would.
#[tokio::test]
async fn an_agent_widening_its_mode_leaves_its_attempt_for_the_owner_across_a_restart() {
    let agent = ScriptedConnector::new(Script::answering([Prompted::Widen("auto")]));
    let f = chat_sessions_over(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())), vec![agy(&agent)]).await;
    let session = f.sessions.try_create_session("widens").await.unwrap();
    let prepared = turn_on_agy(&session, "review this change", false);
    let run = prepared.run_context().run_id.clone();
    Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text("review this change")])).await.unwrap_err();
    let attempt = f.harness.ledger().current(&run).unwrap().unwrap();
    assert_eq!((attempt.phase, attempt.scope.mode.interaction, attempt.scope.restart.effects), (AttemptPhase::NeedsReconciliation, InteractionMode::Plan, AttemptEffects::MayWrite));
    let reason = attempt.report.as_ref().and_then(|r| r.error.clone()).unwrap();
    assert!(reason.starts_with("the agent left its mode `plan` for the wider mode `auto`"), "{reason}");
    assert!(f.harness.ledger().events(&run, 0, 256).unwrap().iter().any(|event| event.kind == "mode_widened"));

    let restarted = super::restart(&f, vec![agy(&agent)]).await;
    assert_eq!(restarted.ledger().current(&run).unwrap().unwrap().phase, AttemptPhase::NeedsReconciliation);
}
