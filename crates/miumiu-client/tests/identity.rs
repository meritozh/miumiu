use axum::{http::HeaderMap, routing::get, Json, Router};
use miumiu_client::{Client, Error, Health, API_VERSION};
use miumiu_contracts::daemon::{DAEMON_HEALTH_NONCE_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER};
use plugin_config::RuntimePaths;
use std::os::unix::fs::PermissionsExt;
use tokio::net::TcpListener;

#[tokio::test]
async fn unproven_or_stale_listener_receives_no_credentials() {
    for version in [2, API_VERSION] {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let cap = paths.memory_operator_capability();
        std::fs::write(&cap, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&cap, std::fs::Permissions::from_mode(0o600)).unwrap();
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        std::fs::write(
            &paths.config,
            serde_json::json!({"daemon":{"port":port,"authToken":"test-token"}}).to_string(),
        )
        .unwrap();
        let app = Router::new().route(
            "/health",
            get(move |headers: HeaderMap| async move {
                assert!(headers.contains_key(DAEMON_HEALTH_NONCE_HEADER));
                assert!(!headers.contains_key(MEMORY_OPERATOR_CAPABILITY_HEADER));
                assert!(!headers.contains_key("authorization"));
                Json(Health {
                    version: "fixture".into(),
                    api_version: version,
                    status: "ok".into(),
                    pid: 1,
                })
            }),
        );
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let result = Client::connect(&paths).await;
        assert!(matches!(
            (version, result),
            (2, Err(Error::Version)) | (API_VERSION, Err(Error::Identity))
        ));
        server.abort();
        let _ = server.await;
    }
}
