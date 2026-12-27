use std::sync::Arc;

use super::client::DaemonClient;
use super::server::ChatServer;
use crate::runtime::chat_runtime::Runtime;

/// In-process daemon fixture. Runtime is seeded by the test, while transport
/// actions use the same authenticated HTTP boundary as production clients.
pub(crate) struct TestServer {
    pub(crate) client: Arc<DaemonClient>,
    shutdown: tokio::sync::watch::Sender<bool>,
    server: ChatServer,
}

impl TestServer {
    pub(crate) async fn start(runtime: Arc<Runtime>) -> Self {
        let capability = format!("test-{}", uuid::Uuid::new_v4());
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let server = ChatServer::start(runtime, 0, None, capability.clone(), receiver)
            .await
            .unwrap();
        let client = Arc::new(DaemonClient::connected_for_test(server.port, capability));
        Self {
            client,
            shutdown,
            server,
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        self.server.abort_for_test();
    }
}

/// A daemon runtime with the selected bundle's features and an OpenAI route to
/// a dead port: everything but a model answer works.
pub(crate) async fn standard_runtime(dir: &tempfile::TempDir) -> Arc<Runtime> {
    standard_runtime_answered_at(dir, "http://127.0.0.1:1").await
}

/// `standard_runtime` whose models answer at `base_url`, an OpenAI API base
/// (its Responses endpoint is `{base_url}/responses`).
pub(crate) async fn standard_runtime_answered_at(dir: &tempfile::TempDir, base_url: &str) -> Arc<Runtime> {
    use serde_json::json;
    let paths = crate::memory::paths::RuntimePaths::resolve(dir.path().join("data").to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let route = json!({"provider":"openai","model":"gpt-4o"});
    let agents = crate::runtime::config::AgentProfilesConfig::from_profile(plugin_config::compiled_default_profile());
    std::fs::write(&paths.config, json!({"workspaceRoot":dir.path(),"agents":agents,
        "llm":{"providers":{"openai":{"apiKey":"test-only","baseUrl":base_url}},"routing":{"chat":route,"general":route}}}).to_string()).unwrap();
    Arc::new(Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap())
}

/// Uses the same sealed ingress admission and canonical history write as /chat.
pub(crate) struct TestHumanTurn {
    pub turn: Arc<crate::runtime::context::ContextTurn>,
    pub aborted: Arc<std::sync::atomic::AtomicBool>,
    _lease: Arc<crate::runtime::context::HumanTurnLease>,
}

impl TestHumanTurn {
    /// Ends the turn as completed, as the runtime ends a turn once its run
    /// ends; the session's next turn may open after it.
    pub(crate) async fn end(self) {
        self.turn.coordinator.close_turn(&self.turn.run, completed(), None).await.unwrap();
    }
}

fn completed() -> mmdb::context::TurnOutcome {
    crate::runtime::context::turn_outcome(crate::runtime::conversation::ConversationStatus::Completed, None, None, None).unwrap()
}

/// Ends, as completed, every turn a test left open in `session`.
async fn complete_turns(context: &crate::runtime::context::ContextCoordinator, session: &str) {
    for run in context.open_runs(session).await.unwrap() {
        let run = crate::runtime::run::RunContext::external(session, &run, &Default::default());
        context.close_turn(&run, completed(), None).await.unwrap();
    }
}
pub(crate) async fn human_turn(
    context: &Arc<crate::runtime::context::ContextCoordinator>,
    session: &str,
    text: &str,
    features: &crate::features::FeatureSnapshot,
    scope: crate::features::FeatureScopeId,
) -> TestHumanTurn {
    human_turn_with_topic(context, session, None, text, features, scope).await
}

pub(crate) async fn human_turn_with_topic(
    context: &Arc<crate::runtime::context::ContextCoordinator>,
    session: &str,
    topic_id: Option<miumiu_core::TopicId>,
    text: &str,
    features: &crate::features::FeatureSnapshot,
    scope: crate::features::FeatureScopeId,
) -> TestHumanTurn {
    let run = crate::runtime::run::RunContext::chat(session, features).with_topic(topic_id);
    let parts = vec![crate::llm::types::ChatContentPart::text(text)];
    let receipt = crate::runtime::chat_requests::accept(
        super::HumanMessageOrigin(()),
        context.state.clone(),
        crate::runtime::chat_requests::ChatRequestReceipt {
            schema_version: 1,
            session_id: session.into(),
            message_id: uuid::Uuid::new_v4().to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
            run: run.clone(),
            content_digest: crate::runtime::chat_requests::content_digest(&parts, &parts).unwrap(),
        },
    )
    .unwrap();
    let mut initial = crate::runtime::conversation::ConversationTurnRecord::new(
        session,
        &run.run_id,
        crate::runtime::run::RunKind::Chat,
        text,
    );
    initial.topic_id = topic_id;
    // A session holds one open turn at a time: the owner's previous message,
    // whose turn the test left open, has ended by the time the next arrives.
    complete_turns(context, session).await;
    let turn = context.begin_turn(run, parts, initial, None).await.unwrap();
    let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lease = turn
        .authorize_user(&receipt, scope, aborted.clone(), features.clone())
        .unwrap();
    TestHumanTurn {
        turn,
        aborted,
        _lease: lease,
    }
}
