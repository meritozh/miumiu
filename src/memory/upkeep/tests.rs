use super::*;
use crate::agent::types::AgentEvent;
use crate::llm::types::ChatContentPart;
use crate::memory::distill::{Class, ProposedChange};
use mmdb::context::SessionState;
use crate::runtime::conversation::{ConversationStatus, ConversationTurnRecord};
use crate::runtime::run::{RunContext, RunKind};
use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use async_trait::async_trait;
use miumiu_contracts::memory as wire;
use miumiu_contracts::model::ModelMessage;
use mmdb::context::{MemoryBody, MemoryClass, MemoryInput, MemoryOrigin};
use std::collections::VecDeque;

/// A distiller that answers from a script and remembers what it was shown.
#[derive(Default)]
struct Scripted {
    replies: Mutex<VecDeque<Result<Vec<ProposedChange>, DistillError>>>,
    shown: Mutex<Vec<Shown>>,
    /// When set, each call waits for a permit.
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

/// One call's input: each record's role and text, and the memories' texts.
#[derive(Debug, Clone)]
struct Shown {
    records: Vec<(DistillSource, String)>,
    memories: Vec<String>,
}

impl Scripted {
    fn replying(replies: impl IntoIterator<Item = Result<Vec<ProposedChange>, DistillError>>) -> Arc<Self> {
        Arc::new(Self { replies: Mutex::new(replies.into_iter().collect()), ..Default::default() })
    }

    fn shown(&self) -> Vec<Shown> {
        self.shown.lock().unwrap().clone()
    }
}

#[async_trait]
impl MemoryDistiller for Scripted {
    async fn propose(&self, input: &DistillInput) -> Result<Vec<ProposedChange>, DistillError> {
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        self.shown.lock().unwrap().push(Shown {
            records: input.records.iter().map(|r| (r.source.clone(), r.text.clone())).collect(),
            memories: input.memories.iter().map(|m| m.body.text.clone()).collect(),
        });
        self.replies.lock().unwrap().pop_front().unwrap_or(Ok(Vec::new()))
    }
}

struct Noop;
#[async_trait]
impl ToolHandler for Noop {
    async fn execute(&self, _: &serde_json::Value, _: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::json!({}))
    }
}

fn tool(name: &str, distillable: bool) -> Tool {
    Tool {
        name: name.into(),
        description: name.into(),
        input_schema: serde_json::json!({ "type": "object" }),
        output_schema: serde_json::json!({}),
        feature: crate::features::FeatureId::new(crate::features::KNOWLEDGE_MEMORY).unwrap(),
        effect: ToolEffectContract::read_only(),
        distillable,
        handler: Arc::new(Noop),
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    runtime: Arc<crate::runtime::chat_runtime::Runtime>,
    context: Arc<ContextCoordinator>,
    store: Arc<RuntimeStore>,
    _registrations: Vec<crate::tools::registry::ToolRegistration>,
}

impl Fixture {
    /// A standard daemon runtime with one distillable tool and one that is not.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = crate::daemon::testing::standard_runtime(&dir).await;
        let registrations = [tool("lookup_web", true), tool("run_shell", false)]
            .into_iter()
            .map(|t| runtime.tool_registry.register_scoped(crate::features::FeatureScopeId::GLOBAL, t).unwrap())
            .collect();
        Self {
            _dir: dir,
            context: runtime.context.clone(),
            store: runtime.store.clone(),
            runtime,
            _registrations: registrations,
        }
    }

    fn upkeep(&self, distiller: Arc<dyn MemoryDistiller>, config: MemoryConfig) -> Arc<MemoryUpkeep> {
        MemoryUpkeep::new(
            self.context.clone(),
            self.store.clone(),
            distiller,
            self.runtime.tool_registry.clone(),
            config,
            self.runtime.session_expirer(),
        )
    }

    async fn finish(self) {
        self.runtime.shutdown(std::time::Duration::from_millis(100)).await.unwrap();
    }

    /// A closed chat turn: the owner's message, optionally a tool call and
    /// its result, and the assistant's answer.
    async fn turn(&self, session: &str, user: &str, tool: Option<(&str, &str)>, answer: &str) {
        let run = RunContext::chat(session, &crate::features::standard_snapshot());
        let record = ConversationTurnRecord::new(session, &run.run_id, RunKind::Chat, user);
        let turn = self.context.begin_turn(run.clone(), vec![ChatContentPart::text(user)], record, None).await.unwrap();
        if let Some((name, result)) = tool {
            let id = format!("{}:call", run.run_id);
            turn.emit(AgentEvent::ToolStart {
                tool_name: name.into(),
                tool_call_id: id.clone(),
                arguments: serde_json::json!({}),
                effect_contract: ToolEffectContract::read_only(),
            })
            .await
            .unwrap();
            turn.emit(AgentEvent::ToolEnd {
                tool_name: name.into(),
                tool_call_id: id,
                result: result.into(),
                success: true,
                outcome: crate::tools::types::ToolOutcome::Succeeded,
                error: None,
            })
            .await
            .unwrap();
        }
        turn.start_model_draft(1, format!("{}:draft", run.run_id)).await.unwrap();
        turn.stream_draft(AgentEvent::TextDelta { delta: answer.into() }).await.unwrap();
        turn.finish_model(&ModelMessage::assistant(answer)).await.unwrap();
        let outcome = crate::runtime::context::turn_outcome(ConversationStatus::Completed, None, None, None).unwrap();
        self.context.close_turn(&run, outcome, None).await.unwrap();
    }

    async fn memories(&self) -> Vec<wire::MemoryView> {
        self.context.memories(None, None, 100).await.unwrap().memories
    }

    async fn remember(&self, class: MemoryClass, origin: MemoryOrigin, text: &str) {
        let body = MemoryBody { class, text: text.into(), origin };
        let sources = match origin {
            MemoryOrigin::Owner => Vec::new(),
            // A distilled memory rests on a message of a session that is no chat session.
            MemoryOrigin::Distilled => {
                let run = RunContext::chat("earlier", &crate::features::standard_snapshot());
                let receipt = self
                    .context
                    .append_once(&run, format!("earlier:{text}"), mmdb::context::HistoryKind::UserMessage, serde_json::json!({ "text": text }))
                    .await
                    .unwrap();
                vec![receipt.pin]
            }
        };
        self.context
            .database
            .context(self.context.access(None, mmdb::Actor::System))
            .unwrap()
            .save_memory(mmdb::OperationId::new(), MemoryInput { body, sources })
            .unwrap();
    }

    fn position(&self, session: &str) -> u64 {
        let store = self.context.database.context(self.context.access(None, mmdb::Actor::System)).unwrap();
        store.history_position(session).unwrap()
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

const MINUTE: i64 = 60_000;

fn add(class: Class, text: &str, sources: &[usize]) -> ProposedChange {
    ProposedChange::Add { class, text: text.into(), sources: sources.to_vec() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_round_writes_add_update_and_forget_then_moves_the_watermark() {
    let f = Fixture::new().await;
    f.remember(MemoryClass::Personal, MemoryOrigin::Distilled, "the owner lives in Paris").await;
    f.remember(MemoryClass::Knowledge, MemoryOrigin::Distilled, "Lyon tram line T1 is closed").await;
    f.turn("s", "I moved from Paris to Lyon last month", None, "Noted, welcome to Lyon").await;
    f.turn("s", "Is the Lyon tram line T1 running again?", Some(("lookup_web", "T1 reopened on 2 December")), "Yes, T1 reopened").await;
    // m1 is the personal memory, m2 the knowledge one; records: 1 user, 2 assistant, 3 user, 4 tool, 5 assistant.
    let distiller = Scripted::replying([Ok(vec![
        ProposedChange::Update { memory: "m1".into(), text: "the owner lives in Lyon".into(), sources: vec![1] },
        ProposedChange::Forget { memory: "m2".into() },
        add(Class::Knowledge, "Lyon tram line T1 reopened on 2 December", &[3, 4]),
    ])]);
    let upkeep = f.upkeep(distiller.clone(), MemoryConfig::default());
    upkeep.run_once(now_ms() + 11 * MINUTE).await;

    let shown = distiller.shown();
    assert_eq!(shown.len(), 1);
    let roles: Vec<_> = shown[0].records.iter().map(|(source, _)| source.clone()).collect();
    assert_eq!(roles, [
        DistillSource::User, DistillSource::Assistant, DistillSource::User,
        DistillSource::Tool { name: "lookup_web".into() }, DistillSource::Assistant,
    ]);
    assert_eq!(shown[0].memories, ["the owner lives in Paris", "Lyon tram line T1 is closed"]);
    let mut texts: Vec<_> = f.memories().await.into_iter().map(|m| (m.text, m.revision, m.origin)).collect();
    texts.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(texts, [
        ("Lyon tram line T1 reopened on 2 December".to_string(), 1, wire::MemoryOrigin::Distilled),
        ("the owner lives in Lyon".to_string(), 2, wire::MemoryOrigin::Distilled),
    ]);
    assert_eq!(upkeep.watermark("s").unwrap(), f.position("s"));
    assert!(f.store.state().get(NS, plan_key("s")).unwrap().is_none());
    // Nothing new: the next tick asks nothing.
    upkeep.run_once(now_ms() + 30 * MINUTE).await;
    assert_eq!(distiller.shown().len(), 1);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_left_by_a_crash_is_written_exactly_once() {
    let f = Fixture::new().await;
    f.turn("s", "My daughter is called Mia", None, "Lovely name").await;
    let proposals = || vec![add(Class::Personal, "the owner's daughter is called Mia", &[1]), add(Class::Knowledge, "Mia is a short form of Maria", &[1])];
    // Crash after the plan is persisted, before any change is written.
    f.upkeep(Scripted::replying([Ok(proposals())]), MemoryConfig::default()).prepare_only("s").await.unwrap();
    let plan = f.store.state().get(NS, plan_key("s")).unwrap().expect("plan persisted");
    assert!(f.memories().await.is_empty());
    assert_eq!(f.upkeep(Scripted::replying([]), MemoryConfig::default()).watermark("s").unwrap(), 0);

    // The restarted process writes it at startup, before anything distills.
    let restarted = f.upkeep(Scripted::replying([]), MemoryConfig::default());
    restarted.recover().await.unwrap();
    assert_eq!(f.memories().await.len(), 2);
    let position = f.position("s");
    assert_eq!(restarted.watermark("s").unwrap(), position);

    // Crash after its changes were written but before the watermark moved:
    // writing the plan again replays the same operations.
    f.store.state().apply(NS, vec![
        StateMutation::Put { key: plan_key("s"), value: plan.value, expected_revision: Some(0) },
        StateMutation::Delete { key: watermark_key("s"), expected_revision: None },
    ]).unwrap();
    let again = Scripted::replying([]);
    let restarted = f.upkeep(again.clone(), MemoryConfig::default());
    restarted.run_once(now_ms() + 11 * MINUTE).await;
    assert_eq!(f.memories().await.len(), 2, "each change is written once");
    assert_eq!(restarted.watermark("s").unwrap(), position);
    assert!(again.shown().is_empty(), "the leftover plan covered the window");
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_takes_whole_records_up_to_32_kib_and_the_rest_waits() {
    let f = Fixture::new().await;
    let long = |tag: &str| format!("{tag} {}", "x".repeat(7 * 1024));
    for i in 0..6 {
        f.turn("s", &long(&format!("question-{i}")), None, &long(&format!("answer-{i}"))).await;
    }
    // A record past 8 KiB is cut to it rather than stalling the session.
    f.turn("s", &"y".repeat(100 * 1024), None, "short").await;
    let distiller = Scripted::replying([]);
    let upkeep = f.upkeep(distiller.clone(), MemoryConfig::default());
    upkeep.run_once(now_ms() + 11 * MINUTE).await;

    let shown = distiller.shown();
    assert!(shown.len() >= 2, "the window was split over rounds");
    let first = &shown[0].records;
    let first_bytes: usize = first.iter().map(|(_, text)| text.len()).sum();
    assert!(first_bytes <= WINDOW_TEXT_BYTES && first.len() == 4, "{} records, {first_bytes} bytes", first.len());
    assert!(first[3].1.starts_with("answer-1"));
    // The second round starts at the first record left out.
    assert!(shown[1].records[0].1.starts_with("question-2"));
    let all: Vec<_> = shown.iter().flat_map(|s| s.records.clone()).collect();
    assert!(all.iter().all(|(_, text)| text.len() <= crate::runtime::context::RECORD_TEXT_BYTES));
    assert_eq!(all.len(), 14, "every record was read once");
    assert_eq!(upkeep.watermark("s").unwrap(), f.position("s"));
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_trusted_route_nothing_is_distilled() {
    let f = Fixture::new().await;
    f.turn("s", "I am allergic to peanuts", None, "Noted").await;
    let distiller = Scripted::replying([Err(DistillError::Untrusted)]);
    let upkeep = f.upkeep(distiller.clone(), MemoryConfig::default());
    upkeep.run_once(now_ms() + 11 * MINUTE).await;
    assert_eq!((distiller.shown().len(), upkeep.watermark("s").unwrap()), (1, 0));
    assert!(f.memories().await.is_empty() && f.store.state().get(NS, plan_key("s")).unwrap().is_none());
    // The session waits before it is tried again.
    upkeep.run_once(now_ms() + 11 * MINUTE + 1).await;
    assert_eq!(distiller.shown().len(), 1);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_distillable_tool_results_reach_the_distiller_and_invalid_changes_are_dropped() {
    let f = Fixture::new().await;
    f.remember(MemoryClass::Personal, MemoryOrigin::Owner, "the owner prefers tea").await;
    f.turn("s", "check the release notes", Some(("run_shell", "SHELL-SECRET-OUTPUT")), "done").await;
    f.turn("s", "what changed in 2.0?", Some(("lookup_web", "2.0 drops Python 3.8")), "It drops 3.8").await;
    // Records: 1 user, 2 assistant, 3 user, 4 tool (lookup_web), 5 assistant; m1 is the owner's memory.
    let distiller = Scripted::replying([Ok(vec![
        add(Class::Personal, "the owner uses Python 3.8", &[4]),
        add(Class::Knowledge, "the assistant said so", &[2]),
        add(Class::Knowledge, "unknown record", &[9]),
        add(Class::Knowledge, "no sources", &[]),
        add(Class::Personal, "the owner prefers tea", &[1]),
        ProposedChange::Update { memory: "m1".into(), text: "the owner prefers coffee".into(), sources: vec![1] },
        ProposedChange::Forget { memory: "m1".into() },
        ProposedChange::Forget { memory: "m7".into() },
        add(Class::Knowledge, "version 2.0 drops Python 3.8", &[3, 4, 4]),
    ])]);
    let upkeep = f.upkeep(distiller.clone(), MemoryConfig::default());
    upkeep.run_once(now_ms() + 11 * MINUTE).await;
    let shown = &distiller.shown()[0];
    assert!(shown.records.iter().all(|(_, text)| !text.contains("SHELL-SECRET-OUTPUT")));
    assert_eq!(shown.records.iter().filter(|(s, _)| matches!(s, DistillSource::Tool { .. })).count(), 1);
    let memories = f.memories().await;
    let texts: Vec<_> = memories.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["the owner prefers tea", "version 2.0 drops Python 3.8"]);
    assert_eq!((memories[0].revision, memories[1].source_count), (1, 2));
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_distill_once_idle_or_after_enough_turns() {
    let f = Fixture::new().await;
    let config = MemoryConfig { distill: crate::runtime::config::DistillConfig { enabled: true, idle_minutes: 10, turns: 3 }, ..Default::default() };
    f.turn("quiet", "I run every morning", None, "Nice").await;
    for i in 0..3 {
        f.turn("busy", &format!("message {i}"), None, "ok").await;
    }
    f.turn("short", "hello", None, "hi").await;
    let distiller = Scripted::replying([]);
    let upkeep = f.upkeep(distiller.clone(), config);
    // Not idle yet: only the session with enough closed turns distills.
    upkeep.run_once(now_ms() + 5 * MINUTE).await;
    assert_eq!(distiller.shown().len(), 1);
    assert_eq!((upkeep.watermark("busy").unwrap(), upkeep.watermark("quiet").unwrap()), (f.position("busy"), 0));
    // Idle long enough: the others follow.
    upkeep.run_once(now_ms() + 11 * MINUTE).await;
    assert_eq!(distiller.shown().len(), 3);
    assert_eq!((upkeep.watermark("quiet").unwrap(), upkeep.watermark("short").unwrap()), (f.position("quiet"), f.position("short")));
    // Disabled, nothing distills.
    f.turn("later", "I play the cello", None, "Lovely").await;
    let off = MemoryConfig { distill: crate::runtime::config::DistillConfig { enabled: false, ..Default::default() }, ..Default::default() };
    let idle = Scripted::replying([]);
    f.upkeep(idle.clone(), off).run_once(now_ms() + 60 * MINUTE).await;
    assert!(idle.shown().is_empty());
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_runs_one_round_at_a_time() {
    let f = Fixture::new().await;
    f.turn("s", "I live in Lyon", None, "Noted").await;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let distiller = Arc::new(Scripted { gate: Some(gate.clone()), ..Default::default() });
    let upkeep = f.upkeep(distiller.clone(), MemoryConfig::default());
    let later = now_ms() + 11 * MINUTE;
    let first = tokio::spawn({
        let upkeep = upkeep.clone();
        async move { upkeep.run_once(later).await }
    });
    // Wait until the first tick holds the session, then tick again.
    while !upkeep.in_flight.lock().unwrap().contains("s") {
        tokio::task::yield_now().await;
    }
    upkeep.run_once(later).await;
    gate.add_permits(2);
    first.await.unwrap();
    assert_eq!(distiller.shown().len(), 1);
    assert_eq!(upkeep.watermark("s").unwrap(), f.position("s"));
    f.finish().await;
}

/// A chat session idle past `decayAfterDays` with something left to distill.
async fn decayed_session(f: &Fixture) -> i64 {
    f.turn("old", "My cat is called Tofu", None, "Cute name").await;
    f.turn("old", "She is three years old", None, "Noted").await;
    now_ms() + 91 * DAY_MS
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decayed_session_expires_only_once_distilled_and_keeps_its_memories() {
    let f = Fixture::new().await;
    let later = decayed_session(&f).await;
    let listed = f.store.get_chat_session_summary("old").await.unwrap().unwrap();
    let default = f.runtime.default_session().await.unwrap().session_id().to_owned();
    let distiller = Scripted::replying([
        Err(DistillError::Failed(anyhow::anyhow!("the model is down"))),
        Ok(vec![add(Class::Personal, "the owner's cat Tofu is three", &[1, 3])]),
    ]);
    let upkeep = f.upkeep(distiller.clone(), MemoryConfig::default());
    // Distilling fails: the session stays as it is.
    upkeep.run_once(later).await;
    assert_eq!(f.context.session_state("old").await.unwrap(), SessionState::Active);
    // Once it is distilled to its last record, it expires in the same tick.
    upkeep.run_once(later + 2 * MINUTE).await;
    assert_eq!(distiller.shown().len(), 2);
    assert!(matches!(f.context.session_state("old").await.unwrap(), SessionState::Expired { .. }));
    let memories = f.memories().await;
    assert_eq!(memories.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["the owner's cat Tofu is three"]);
    let detail = f.context.memory_detail(&memories[0].id).await.unwrap();
    assert!(detail.sources.iter().all(|s| s.state == wire::MemorySourceState::Expired));
    // The list keeps what it showed, marked expired.
    let expired = f.store.get_chat_session_summary("old").await.unwrap().unwrap();
    assert_eq!(
        (&expired.title, &expired.preview, expired.turn_count, expired.updated_at_ts),
        (&listed.title, &listed.preview, listed.turn_count, listed.updated_at_ts)
    );
    assert!(expired.expired_at_ts.is_some() && listed.expired_at_ts.is_none());
    // The idle default session expires as well, and a fresh one takes its place.
    assert!(matches!(f.context.session_state(&default).await.unwrap(), SessionState::Expired { .. }));
    assert_ne!(f.runtime.default_session().await.unwrap().session_id(), default);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_trusted_route_a_decayed_session_does_not_expire() {
    let f = Fixture::new().await;
    let later = decayed_session(&f).await;
    let upkeep = f.upkeep(Scripted::replying([Err(DistillError::Untrusted), Err(DistillError::Untrusted)]), MemoryConfig::default());
    upkeep.run_once(later).await;
    upkeep.run_once(later + 2 * MINUTE).await;
    assert_eq!(f.context.session_state("old").await.unwrap(), SessionState::Active);
    assert!(f.memories().await.is_empty());
    // Decay off: nothing expires however long a session sits.
    let never = MemoryConfig { decay_after_days: 0, ..Default::default() };
    f.upkeep(Scripted::replying([]), never).run_once(later + 3650 * DAY_MS).await;
    assert_eq!(f.context.session_state("old").await.unwrap(), SessionState::Active);
    f.finish().await;
}

/// With the distiller off, a decayed session expires directly; then it is
/// listed as expired, opens empty and takes no message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_distillation_off_a_decayed_session_expires_and_is_shown_expired() {
    let f = Fixture::new().await;
    let later = decayed_session(&f).await;
    let server = crate::daemon::testing::TestServer::start(f.runtime.clone()).await;
    let client = &server.client;
    let before = client.session("old").await.unwrap();
    assert!(!before.conversations.is_empty() && before.expired_at_ts.is_none());
    let off = MemoryConfig { distill: crate::runtime::config::DistillConfig { enabled: false, ..Default::default() }, ..Default::default() };
    let distiller = Scripted::replying([]);
    let mut events = f.runtime.control_events().subscribe();
    f.upkeep(distiller.clone(), off).run_once(later).await;
    assert!(distiller.shown().is_empty());
    let SessionState::Expired { at_ms } = f.context.session_state("old").await.unwrap() else { panic!("expired") };
    // Clients are told: the session list they get shows it expired.
    let mut told = false;
    while let Ok(event) = events.try_recv() {
        if let crate::daemon::protocol::DaemonEventPayload::SessionsChanged(sessions) = event {
            told |= sessions.iter().any(|s| s.session_id == "old" && s.expired_at_ts == Some(at_ms as u64));
        }
    }
    assert!(told, "an expiry pushes the session list");

    let snapshot = client.session("old").await.unwrap();
    assert!(snapshot.conversations.is_empty() && snapshot.tools.is_empty());
    assert_eq!(snapshot.expired_at_ts, Some(at_ms as u64));
    // A read that loads the session still answers.
    assert_eq!(client.list_topics("old").await.unwrap().session_id, "old");
    let listed = client.bootstrap().await.unwrap().sessions;
    let old = listed.iter().find(|s| s.session_id == "old").expect("still listed");
    assert_eq!((old.title.as_str(), old.expired_at_ts), ("My cat is called Tofu", Some(at_ms as u64)));

    let message = crate::daemon::client::ChatSubmission::new("still there?".into(), "still there?".into());
    let refused = client.submit_chat("old", &message).await.err().expect("refused").to_string();
    assert!(refused.contains("409"), "{refused}");
    let fork = client.post_json::<serde_json::Value, _>("/v1/sessions/old/fork", &serde_json::json!({})).await.unwrap_err().to_string();
    assert!(fork.contains("409"), "{fork}");
    // Renaming it still works.
    let renamed = f.store.update_session_metadata("old", Some(Some("Tofu".into())), None).await.unwrap().unwrap();
    assert_eq!((renamed.title.as_str(), renamed.expired_at_ts), ("Tofu", Some(at_ms as u64)));
    drop(server);
    f.finish().await;
}
