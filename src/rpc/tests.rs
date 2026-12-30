//! Exercise concurrent callers over one real multiplexed connection.
mod interop;
use super::*;
use crate::llm::{
    magpie::{fixture_model, Upstream},
    providers::{
        mock::{MockModel, MockStreamEvent as Mock},
        ConnectModel,
    },
};
use miumiu_client::rpc::{Request, Response, RpcClient as Client};
use plugin_config::RuntimePaths;
use serde_json::json;
use std::{fs, sync::Arc, time::Duration};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Server {
    _dir: tempfile::TempDir,
    app: Arc<Composition>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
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
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().join("data").to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let mut config = json!({});
        let route = json!({"model":"fixture"});
        config["magpie"] = json!({"apiKey":"fixture"});
        config["llm"] = json!({"routing":{"chat":route,"general":route}});
        configure(&mut config);
        fs::write(&paths.config, config.to_string()).unwrap();
        let model = MockModel::from_stream_turns(turns);
        let connect: ConnectModel = Arc::new(move |_| Ok(Arc::new(model.clone())));
        let app = Arc::new(
            Composition::start_with(
                &paths,
                Upstream::fixed(vec![fixture_model("fixture", "a")], connect),
            )
            .await
            .unwrap(),
        );
        let (parent, peer) = tokio::io::duplex(4096);
        let root = paths.root.clone();
        let running = phase::Core::Ready(app.clone());
        let task = tokio::spawn(async move {
            let lease = crate::composition::reset::state_lease(&paths)?;
            server::serve(peer, &paths, &lease, CancellationToken::new(), async {
                Ok(running)
            })
            .await
        });
        let a = Client::connect(parent, root).await.unwrap();
        Self {
            _dir: dir,
            app,
            task,
            b: a.clone(),
            a,
        }
    }

    async fn shutdown(self) {
        drop(self.app);
        let result = timeout(Duration::from_secs(10), self.a.request(Request::Shutdown))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Response::Unit));
        self.task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn agent_options_are_scoped_to_external_sessions() {
    let server = Server::configured([], |config| {
        config["harnesses"] = json!({
            "review":{"kind":"acp","command":"unused","modes":{"plan":"plan"}}
        });
    })
    .await;
    let client = &server.a;
    let builtin = client.open(&wire::Open::default()).await.unwrap();
    let mut change = wire::AgentOptionChange {
        option: "model".into(),
        value: Some(miumiu_core::AgentOptionValue::Choice("large".into())),
    };
    assert!(matches!(
        client.set_agent_option(builtin, &change).await,
        Err(RpcError::InvalidInput(_))
    ));
    let id = client
        .open(&wire::Open {
            options: Some(wire::Options {
                agent: wire::Agent::External {
                    profile: "review".into(),
                },
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    client.set_agent_option(id, &change).await.unwrap();
    assert_eq!(
        server
            .b
            .session(id)
            .await
            .unwrap()
            .agent_options
            .get("model"),
        change.value.as_ref()
    );
    change.value = None;
    client.set_agent_option(id, &change).await.unwrap();
    assert!(server.b.session(id).await.unwrap().agent_options.is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn session_capabilities_report_the_open_builtin_session() {
    let server = Server::start([]).await;
    let id = server.a.open(&wire::Open::default()).await.unwrap();
    let view = server.a.session_capabilities(wire::rpc::SessionId(id)).await.unwrap();
    assert!(view.profile.current);
    let miumiu_core::capabilities::AgentCapabilities::Builtin(agent) = view.agent else {
        panic!("expected builtin session")
    };
    assert!(agent.bound && !agent.tools.is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn incognito_open_and_fork_enforce_the_frozen_memory_grant() {
    let server = Server::start([]).await;
    let client = &server.a;
    let normal = client.open(&wire::Open::default()).await.unwrap();
    assert!(client.session(normal).await.unwrap().head.memory);
    let id = client
        .open(&wire::Open {
            options: Some(wire::Options {
                memory: wire::SessionMemory::Off,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!client.session(id).await.unwrap().head.memory);
    let mut fork: wire::Open = serde_json::from_value(json!({
        "fork": {"session":id, "at":null}, "options":{}
    }))
    .unwrap();
    assert!(matches!(
        client.open(&fork).await,
        Err(RpcError::InvalidInput(_))
    ));
    fork.options = None;
    let exact = client.open(&fork).await.unwrap();
    assert!(!client.session(exact).await.unwrap().head.memory);
    server.shutdown().await;
}

#[tokio::test]
async fn pinned_effort_is_projected_without_changing_the_default() {
    let server = Server::start([]).await;
    let a = &server.a;
    a.refresh_models().await.unwrap();
    let before = a.bootstrap().await.unwrap().chat_route;
    let reasoning_effort = Some(miumiu_core::llm::ReasoningEffort::High);
    let id = a
        .open(&wire::Open {
            fork: None,
            options: Some(wire::Options {
                agent: wire::Agent::Pinned {
                    model: "fixture".into(),
                    reasoning_effort,
                },
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    assert_eq!(
        a.session(id).await.unwrap().head.route,
        Some(wire::SessionRoute {
            binding: wire::RouteBinding::Pinned,
            model: "fixture".into(),
            reasoning_effort
        })
    );
    assert_eq!(a.bootstrap().await.unwrap().chat_route, before);
    server.shutdown().await;
}

#[tokio::test]
async fn store_failure_retires_the_connection_and_restart_reads_durable_state() {
    let server = Server::start([]).await;
    let saved = server
        .app
        .create_project("durable".into(), None, None)
        .await
        .unwrap();
    let paths = server.app.paths().clone();
    // The blocking reader can cancel the host before its caller wakes up.
    // The drain must account for that caller's reference to the composition.
    let app = server.app.clone();
    let injection = server.app.spawn(move |_| async move {
        app.kernel().inject_read_failure().await;
    });
    drop(server.app);
    injection.await.unwrap();
    let error = timeout(Duration::from_secs(5), server.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), "kernel stopped");
    server.a.closed().await;
    assert!(server.a.bootstrap().await.is_err());
    let restarted =
        Composition::start_with(&paths, Upstream::fixed(vec![], Arc::new(|_| panic!())))
            .await
            .unwrap();
    assert_eq!(restarted.projects().await.unwrap()[0].record, saved.record);
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_tracked_work_before_acknowledging() {
    let server = Server::start([]).await;
    let (release, wait) = tokio::sync::oneshot::channel();
    let stopped = server.app.cancellation();
    server.app.spawn(|_| async move {
        wait.await.unwrap();
    });
    let shutdown = tokio::spawn(server.shutdown());
    timeout(Duration::from_secs(5), stopped.cancelled())
        .await
        .unwrap();
    assert!(!shutdown.is_finished());
    release.send(()).unwrap();
    shutdown.await.unwrap();
}

#[tokio::test]
async fn settings_reload_and_profile_changes_distinguish_disk_from_live_drivers() {
    let server = Server::start([]).await;
    let a = &server.a;
    assert!(!a.setup_status().await.unwrap().needs_setup);
    let initial = a.settings().await.unwrap();
    assert_eq!(initial.magpie.api_key_masked.as_deref(), Some("••••"));
    assert_eq!(a.refresh_models().await.unwrap().models.len(), 1);
    let bad = wire::UpdateSettingsRequest {
        chat_route: Some(wire::ModelRouteRequest {
            model: "absent".into(),
            reasoning_effort: None,
        }),
        appearance: Some("dark".into()),
        ..Default::default()
    };
    assert!(matches!(
        a.update_settings(&bad).await,
        Err(RpcError::InvalidInput(_))
    ));
    assert_eq!(a.settings().await.unwrap().appearance, initial.appearance);
    let update = wire::UpdateSettingsRequest {
        appearance: Some("dark".into()),
        language: Some(plugin_config::DesktopLanguage::Zh),
        ..Default::default()
    };
    assert!(!a.update_settings(&update).await.unwrap().restart_required);
    assert_eq!(server.b.settings().await.unwrap().appearance, "dark");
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

fn conflict<T>(result: Reply<T>, revision: Option<u64>) {
    assert!(matches!(result,Err(RpcError::Conflict{revision:r,..}) if r==revision))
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
    assert_eq!(
        updated.project.workspace_root,
        created.project.workspace_root
    );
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
    let created = a
        .create_project(&wire::CreateProjectRequest {
            name: "Project".into(),
            instructions: Some("Original".into()),
            workspace_root: None,
        })
        .await
        .unwrap();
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

fn input(text: &str) -> wire::rpc::Input {
    wire::rpc::Input {
        receipt_id: Uuid::new_v4(),
        parts: vec![wire::rpc::InputPart::Text(text.to_owned())],
        reply_to: None,
        when_busy: wire::WhenBusy::Queue,
        self_contained: false,
    }
}

#[tokio::test]
async fn session_search_tracks_rename_and_purge() {
    let server = Server::start([]).await;
    let (a, b) = (&server.a, &server.b);
    let id = a.open(&wire::Open::default()).await.unwrap();
    let mut query = wire::SessionSearchQuery {
        query: "dep".into(),
        limit: None,
    };
    a.set_title(id, Some("Deployment".into())).await.unwrap();
    let result = b.search_sessions(&query).await.unwrap();
    assert_eq!(result.hits.len(), 1);
    assert_eq!(result.hits[0].session_id, id);
    assert!(result.hits[0].title_match);
    a.set_title(id, Some("Release".into())).await.unwrap();
    assert!(b.search_sessions(&query).await.unwrap().hits.is_empty());
    query.query = "release".into();
    assert_eq!(b.search_sessions(&query).await.unwrap().hits.len(), 1);
    let preview = a.preview_purge(id).await.unwrap();
    assert!(a.purge(id, preview.digest).await.unwrap().purged);
    assert!(b.search_sessions(&query).await.unwrap().hits.is_empty());
    server.shutdown().await;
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
    msg.parts
        .push(wire::rpc::InputPart::Image(b"not an image".to_vec()));
    assert!(matches!(
        a.input(id, msg.clone()).await,
        Err(RpcError::InvalidInput(_))
    ));
    let png="iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aZnQAAAAASUVORK5CYII=";
    msg.parts[1] = wire::rpc::InputPart::Image(STANDARD.decode(png).unwrap());
    let receipt = a.input(id, msg.clone()).await.unwrap();
    assert_eq!(receipt, wire::Receipt::Accepted { seq: 1 });
    assert_eq!(b.input(id, msg.clone()).await.unwrap(), receipt);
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
        Err(RpcError::NotFound(_))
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
        Some(wire::Fork {
            session: id,
            at: end
        })
    );
    conflict(a.purge(id, stale.digest).await, None);
    let current = b.preview_purge(id).await.unwrap();
    assert!(current.forks.contains(&branch));
    assert!(a.purge(id, current.digest).await.unwrap().purged);
    assert!(matches!(
        b.input(id, msg.clone()).await,
        Err(RpcError::Gone(_))
    ));
    assert_eq!(a.blob(branch, blob).await.unwrap(), bytes);
    server.shutdown().await;
}
