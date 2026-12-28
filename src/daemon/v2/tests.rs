use super::*;
use axum::http::StatusCode;
use miumiu_client::Client;
use miumiu_contracts::daemon::MEMORY_OPERATOR_CAPABILITY_HEADER;
use serde_json::json;
use std::{fs, path::Path, time::Duration};
use tokio::{net::TcpListener, time::timeout};

async fn listen() -> (tempfile::TempDir, RuntimePaths, TcpListener) {
    let dir = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::resolve(dir.path().join("data").to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    fs::write(
        &paths.config,
        json!({"daemon":{"port":port,"authToken":"fixture-token"}}).to_string(),
    )
    .unwrap();
    (dir, paths, socket)
}

#[tokio::test]
async fn setup_authenticates_before_configuration_and_opens_no_store() {
    let (_dir, paths, socket) = listen().await;
    let address = socket.local_addr().unwrap();
    let done = CancellationToken::new();
    let app = setup_router(&paths, done.clone()).unwrap();
    let drain = done.clone();
    let server = tokio::spawn(async move {
        axum::serve(socket, app)
            .with_graceful_shutdown(drain.cancelled_owned())
            .await
            .unwrap();
    });
    let client = Client::connect_or_start(&paths, Path::new("/unused"))
        .await
        .unwrap();
    assert!(client.setup_status().await.unwrap().needs_setup);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{address}/v2/setup/status");
    let request = || http.get(&url);
    assert_eq!(
        request().send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let cap = load_or_create_capability(&paths.memory_operator_capability()).unwrap();
    let private = || request().header(MEMORY_OPERATOR_CAPABILITY_HEADER, &cap);
    assert_eq!(
        private()
            .bearer_auth("fixture-token")
            .header(wire::API_VERSION_HEADER, 2)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UPGRADE_REQUIRED
    );
    assert_eq!(
        private()
            .header(wire::API_VERSION_HEADER, 3)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let bad = wire::SetupRequest {
        provider: crate::llm::types::ProviderId::OpenAi,
        api_key: String::new(),
        base_url: String::new(),
        model: String::new(),
        add_cua_mcp: false,
        cua_path: None,
    };
    assert!(client.setup(&bad).await.is_err());
    assert!(!done.is_cancelled());
    assert!(client.skip_setup().await.unwrap().saved);
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert!(done.is_cancelled());
    assert!(!Path::new(&paths.store_dir).exists());
}
