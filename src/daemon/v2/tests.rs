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

use crate::llm::{
    providers::{
        mock::{MockModel, MockStreamEvent as Mock},
        ConnectModel,
    },
    types::ProviderId,
};

struct Server {
    _dir: tempfile::TempDir,
    app: App,
    http: tokio::task::JoinHandle<()>,
    a: Client,
    b: Client,
}

impl Server {
    async fn start(turns: impl IntoIterator<Item = Vec<Mock>>) -> Self {
        let (dir, paths, socket) = listen().await;
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.config).unwrap()).unwrap();
        let route = json!({"provider":"openai","model":"fixture"});
        config["llm"] = json!({"providers":{"openai":{"apiKey":"fixture"}},"routing":{"chat":route,"general":route}});
        fs::write(&paths.config, config.to_string()).unwrap();
        fs::write(&paths.catalog,json!([{"provider":"openai","id":"fixture","name":"Offline",
        "limit":{"context":128000,"output":4096},"capabilities":{"tools":true,"reasoning":true,"attachment":true,"modalities":{"input":["text","image"],"output":["text"]}}}]).to_string()).unwrap();
        let model = MockModel::from_stream_turns(turns);
        let connect: ConnectModel = Arc::new(move |_, _| Ok(Arc::new(model.clone())));
        let app = Arc::new(
            Composition::start_with_providers(&paths, [(ProviderId::OpenAi, connect)])
                .await
                .unwrap(),
        );
        let routes = router(app.clone()).unwrap();
        let stop = app.cancellation();
        let http = tokio::spawn(async move {
            axum::serve(socket, routes)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
                .unwrap();
        });
        let a = Client::connect(&paths).await.unwrap();
        let b = Client::connect(&paths).await.unwrap();
        Self {
            _dir: dir,
            app,
            http,
            a,
            b,
        }
    }

    async fn shutdown(self) {
        self.app.cancellation().cancel();
        timeout(Duration::from_secs(5), self.http)
            .await
            .unwrap()
            .unwrap();
        let app = Arc::try_unwrap(self.app)
            .ok()
            .expect("HTTP handlers released composition");
        timeout(Duration::from_secs(10), app.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn settings_reload_and_profile_changes_distinguish_disk_from_live_drivers() {
    let server = Server::start([]).await;
    let a = &server.a;
    assert!(!a.setup_status().await.unwrap().needs_setup);
    let initial = a.settings().await.unwrap();
    let provider = initial.providers.iter().find(|p| p.id == "openai").unwrap();
    assert!(provider.authenticated);
    assert_ne!(provider.api_key_masked.as_deref(), Some("fixture"));
    assert_eq!(a.catalog(Some("openai")).await.unwrap().len(), 1);
    let update = wire::UpdateSettingsRequest {
        appearance: Some("dark".into()),
        language: Some(plugin_config::DesktopLanguage::Zh),
        ..Default::default()
    };
    assert!(!a.update_settings(&update).await.unwrap().restart_required);
    assert_eq!(server.b.settings().await.unwrap().appearance, "dark");
    let route = wire::ModelRouteRequest {
        provider: "openai".into(),
        model: "fixture".into(),
        reasoning_effort: None,
    };
    assert_eq!(a.set_chat_route(&route).await.unwrap().model, "fixture");
    let profile = wire::Profile {
        id: "review".into(),
        driver: serde_json::from_value(
            json!({"kind":"acp","command":"unused","modes":{"plan":"plan"}}),
        )
        .unwrap(),
    };
    assert!(a.save_profile(&profile).await.unwrap().restart_required);
    assert_eq!(server.b.profiles().await.unwrap()[0].id, "review");
    let active = server.b.candidates().await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, "builtin");
    server.shutdown().await;
}

fn conflict<T>(result: wire::Result<T>, revision: Option<u64>) {
    assert!(matches!(result,Err(wire::Error::Http{status:409,revision:r,..}) if r==revision))
}

#[tokio::test]
async fn project_and_layout_cas_survive_two_writers_and_recreation() {
    let server = Server::start([]).await;
    let (a, b) = (&server.a, &server.b);
    let project = server._dir.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("include.txt"), "fixture").unwrap();
    let new = wire::CreateProjectRequest {
        name: "  New  Project  ".into(),
        workspace_root: Some(project.to_string_lossy().into_owned()),
        instructions: None,
    };
    let created = a.create_project(&new).await.unwrap();
    let id = created.project.id;
    assert_eq!(b.projects().await.unwrap()[0].project.name, "New Project");
    let files = b
        .workspace_files(&wire::WorkspaceFilesQuery {
            project_id: Some(id.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(files.files, ["include.txt"]);
    let patch = wire::PatchProject {
        expected_revision: created.revision,
        patch: wire::UpdateProjectRequest {
            instructions: Some(Some("Rules".into())),
            ..Default::default()
        },
    };
    let updated = b.update_project(&id, &patch).await.unwrap();
    conflict(a.update_project(&id, &patch).await, Some(updated.revision));
    conflict(
        a.delete_project(&id, created.revision).await,
        Some(updated.revision),
    );
    b.delete_project(&id, updated.revision).await.unwrap();
    assert!(a.bootstrap().await.unwrap().projects.is_empty());
    let layout = wire::PutDesktopLayout {
        format: wire::LayoutFormat::try_from("layout.v2".to_string()).unwrap(),
        value: json!({"nested":[null,"漢"]}),
        expected_revision: 0,
    };
    let first = a.put_layout(&layout).await.unwrap();
    assert_eq!(b.layout().await.unwrap().value, layout.value);
    conflict(b.put_layout(&layout).await, Some(first.revision));
    b.delete_layout(first.revision).await.unwrap();
    let second = b.put_layout(&layout).await.unwrap();
    assert!(second.revision > first.revision);
    conflict(a.delete_layout(first.revision).await, Some(second.revision));
    server.shutdown().await;
}
