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

/// Uses the same sealed ingress admission and canonical history write as /chat.
pub(crate) struct TestHumanTurn {
    pub turn: Arc<crate::runtime::context::ContextTurn>,
    pub aborted: Arc<std::sync::atomic::AtomicBool>,
    _lease: Arc<crate::runtime::context::HumanTurnLease>,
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
