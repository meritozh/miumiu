mod interop;
use super::*;
use axum::http::StatusCode;
use miumiu_client::Client;
use miumiu_client::daemon::MEMORY_OPERATOR_CAPABILITY_HEADER;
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
    let stale = private()
        .bearer_auth("fixture-token")
        .header(wire::API_VERSION_HEADER, 3)
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::UPGRADE_REQUIRED);
    assert_eq!(stale.headers()[wire::API_VERSION_HEADER], "4");
    assert_eq!(
        private()
            .header(wire::API_VERSION_HEADER, wire::API_VERSION)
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
    app: Arc<Composition>,
    http: tokio::task::JoinHandle<()>,
    a: Client,
    b: Client,
}

impl Server {
    async fn start(turns: impl IntoIterator<Item = Vec<Mock>>) -> Self {
        Self::configured(turns, |_| {}).await
    }

    async fn configured(
        turns: impl IntoIterator<Item = Vec<Mock>>,
        configure: impl FnOnce(&mut serde_json::Value),
    ) -> Self {
        let (dir, paths, socket) = listen().await;
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.config).unwrap()).unwrap();
        let route = json!({"provider":"openai","model":"fixture"});
        config["llm"] = json!({"providers":{"openai":{"apiKey":"fixture"}},"routing":{"chat":route,"general":route}});
        configure(&mut config);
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
        timeout(Duration::from_secs(10), self.app.shutdown_shared())
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn shutdown_waits_for_the_last_router_after_the_server_returns() {
    let server = Server::start([]).await;
    let connection = router(server.app.clone()).unwrap();
    server.app.cancellation().cancel();
    timeout(Duration::from_secs(5), server.http)
        .await
        .unwrap()
        .unwrap();
    let shutdown = server.app.shutdown_shared();
    tokio::pin!(shutdown);
    assert!(futures::poll!(&mut shutdown).is_pending());
    drop(connection);
    timeout(Duration::from_secs(10), shutdown)
        .await
        .unwrap()
        .unwrap();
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
            instructions: Some(Some("  Rules  ".into())),
            ..Default::default()
        },
    };
    let updated = b.update_project(&id, &patch).await.unwrap();
    assert_eq!(updated.project.instructions.as_deref(), Some("Rules"));
    assert_eq!(updated.project.created_at_ts, created.project.created_at_ts);
    assert_eq!(updated.project.workspace_root, created.project.workspace_root);
    conflict(a.update_project(&id, &patch).await, Some(updated.revision));
    conflict(
        a.delete_project(&id, created.revision).await,
        Some(updated.revision),
    );
    b.delete_project(&id, updated.revision).await.unwrap();
    let bootstrap = a.bootstrap().await.unwrap();
    assert!(bootstrap.projects.is_empty());
    assert!(bootstrap.features.iter().any(|id| id == "knowledge/memory"));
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

#[tokio::test]
async fn concurrent_project_patches_have_one_winner_and_preserve_omitted_fields() {
    let server = Server::start([]).await;
    let (a, b) = (&server.a, &server.b);
    let created = a.create_project(&wire::CreateProjectRequest {
        name: "Project".into(),
        instructions: Some("Original".into()),
        workspace_root: None,
    }).await.unwrap();
    let id = &created.project.id;
    let rename = wire::PatchProject {
        expected_revision: created.revision,
        patch: wire::UpdateProjectRequest {
            name: Some("  New    title ".into()),
            ..Default::default()
        },
    };
    let clear = wire::PatchProject {
        expected_revision: created.revision,
        patch: wire::UpdateProjectRequest {
            instructions: Some(None),
            ..Default::default()
        },
    };
    let (left, right) = tokio::join!(a.update_project(id, &rename), b.update_project(id, &clear));
    let (winner, loser) = match (left, right) {
        (Ok(row), other) => {
            assert_eq!(row.project.name, "New title");
            assert_eq!(row.project.instructions.as_deref(), Some("Original"));
            (row, other)
        }
        (other, Ok(row)) => {
            assert_eq!(row.project.name, "Project");
            assert_eq!(row.project.instructions, None);
            (row, other)
        }
        errors => panic!("both edits failed: {errors:?}"),
    };
    conflict(loser, Some(winner.revision));
    assert_eq!(winner.revision, created.revision + 1);
    assert_eq!(b.projects().await.unwrap()[0].project, winner.project);
    server.shutdown().await;
}

use uuid::Uuid;

fn input(text: &str) -> wire::Input {
    wire::Input {
        receipt_id: Uuid::new_v4(),
        parts: vec![wire::InputPart::Text {
            text: text.to_owned(),
        }],
        reply_to: None,
        when_busy: wire::WhenBusy::Queue,
        self_contained: false,
    }
}

#[tokio::test]
async fn frozen_media_and_history_survive_a_fork_and_digest_confirmed_purge() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use miumiu_core::permission::InteractionMode;
    let server = Server::start([vec![Mock::reasoning("private"), Mock::text("seen")]]).await;
    let (a, b) = (&server.a, &server.b);
    let id = a.open(&wire::Open::default()).await.unwrap();
    b.set_title(id, Some("Original".into())).await.unwrap();
    assert_eq!(
        a.sessions().await.unwrap()[0].title.as_deref(),
        Some("Original")
    );
    let mut msg = input("look");
    msg.parts.push(wire::InputPart::Image {
        base64: STANDARD.encode("not an image"),
    });
    assert!(matches!(
        a.input(id, &msg).await,
        Err(wire::Error::Http { status: 400, .. })
    ));
    let png="iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aZnQAAAAASUVORK5CYII=";
    msg.parts[1] = wire::InputPart::Image { base64: png.into() };
    let receipt = a.input(id, &msg).await.unwrap();
    assert_eq!(receipt, wire::Receipt::Accepted { seq: 1 });
    assert_eq!(b.input(id, &msg).await.unwrap(), receipt);
    let entries = interop::through_end(&mut b.watch(id, None)).await;
    let end = entries.last().unwrap().seq;
    let latest = b
        .history(
            id,
            &wire::HistoryQuery {
                before: None,
                limit: Some(1),
            },
        )
        .await
        .unwrap();
    assert_eq!(latest.before, Some(end));
    let older = b
        .history(
            id,
            &wire::HistoryQuery {
                before: latest.before,
                limit: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(older.entries.len() as u64, end - 1);
    assert!(!serde_json::to_string(&older).unwrap().contains("private"));
    let wire::Content::Input { parts, .. } = &older.entries[0].content else {
        panic!("missing input")
    };
    let wire::Part::Media { blob, mime } = &parts[1] else {
        panic!("missing image")
    };
    assert_eq!(mime, "image/png");
    let bytes = STANDARD.decode(png).unwrap();
    assert_eq!(a.blob(id, blob).await.unwrap(), bytes);
    let other = b.open(&wire::Open::default()).await.unwrap();
    assert!(matches!(
        b.blob(other, blob).await,
        Err(wire::Error::Http { status: 404, .. })
    ));
    let stale = b.preview_purge(id).await.unwrap();
    let fork = wire::Open {
        fork: Some(wire::ForkRequest {
            session: id,
            at: Some(end),
        }),
        options: None,
    };
    let branch = b.open(&fork).await.unwrap();
    let project = a
        .create_project(&wire::CreateProjectRequest {
            name: "moved".into(),
            workspace_root: Some(server._dir.path().to_string_lossy().into_owned()),
            instructions: None,
        })
        .await
        .unwrap();
    let moved = b
        .open(&wire::Open {
            options: Some(wire::Options {
                project_id: Some(project.project.id.clone()),
                ..Default::default()
            }),
            ..fork.clone()
        })
        .await
        .unwrap();
    let new_head = b.session(moved).await.unwrap().head;
    assert_eq!(new_head.project_id, Some(project.project.id));
    assert_eq!(new_head.epoch, 2);
    assert_eq!(
        new_head.workspace_root,
        server._dir.path().canonicalize().unwrap().to_string_lossy()
    );
    let mode = wire::Mode {
        runtime: None,
        interaction: Some(InteractionMode::Plan),
    };
    a.change_mode(id, &mode).await.unwrap();
    assert_eq!(
        b.session(id).await.unwrap().mode.interaction,
        InteractionMode::Plan
    );
    assert_eq!(
        b.session(branch).await.unwrap().head.forked_from,
        Some(wire::Fork { session: id, at: end })
    );
    conflict(a.purge(id, stale.digest).await, None);
    let current = b.preview_purge(id).await.unwrap();
    assert!(current.forks.contains(&branch));
    assert!(a.purge(id, current.digest).await.unwrap().purged);
    assert!(matches!(
        b.input(id, &msg).await,
        Err(wire::Error::Http { status: 410, .. })
    ));
    assert_eq!(a.blob(branch, blob).await.unwrap(), bytes);
    server.shutdown().await;
}
