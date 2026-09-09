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
