//! An ACP agent through the session entry: routed, pumped, settled and
//! projected as every driver is, against a scripted agent on a duplex.
use super::{chat_sessions_over, ChatSessions};
use crate::harness::drivers::acp_peer::{Prompted, Script, ScriptedAgent};
use crate::harness::{ledger::AttemptPhase, HarnessSelection};
use crate::llm::types::ChatContentPart;
use crate::runtime::{chat_runtime::SessionAgent, conversation::ConversationItemContent, conversation::ConversationStatus};
use miumiu_contracts::permission::InteractionMode;
use plugin_config::{AcpAgentConfig, AcpModes};
use std::sync::Arc;

/// The driver of `acpAgents.agy`, starting `agent`.
fn agy(agent: &ScriptedAgent) -> Arc<dyn crate::harness::HarnessDriver> {
    let entry = AcpAgentConfig {
        command: "agy".into(),
        args: vec!["acp".into()],
        env: Vec::new(),
        model: None,
        modes: AcpModes { plan: Some("plan".into()), ..Default::default() },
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
/// turn, and binds the agent's session. The session's next turn, disclosing
/// its history, continues that session: the agent loads it, and what it
/// replays of the first answer stays out of the second.
#[tokio::test]
async fn an_acp_agent_answers_a_chat_turn_and_continues_its_session() {
    use crate::agent::types::AgentEvent;
    let release = Arc::new(tokio::sync::Notify::new());
    let script = Script {
        replay: vec!["the agent's review"],
        ..Script::answering([Prompted::Held { chunk: "the agent's review", release: release.clone() }, Prompted::Answer {
            chunks: vec!["a second look"],
            stop: agent_client_protocol::v1::schema::StopReason::EndTurn,
        }])
    };
    let agent = ScriptedAgent::new(script);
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

    let prepared = turn_on_agy(&session, "look again", true);
    let second = prepared.run_context().run_id.clone();
    Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text("look again")])).await.unwrap();
    assert_eq!(answered(&f, "acp", &second).await, (vec!["a second look".to_owned()], ConversationStatus::Completed));
    let seen = agent.seen.lock().unwrap();
    assert_eq!((seen.loaded.as_slice(), seen.new_sessions.len()), (["session-1".to_owned()].as_slice(), 1));
    assert!(seen.prompts[0].contains("review this change") && seen.prompts[1].contains("look again"), "{:?}", seen.prompts);
}
