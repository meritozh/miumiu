//! Real helper, anonymous sockets and isolated data roots. No model calls.
#![cfg(unix)]
use miumiu_client::{rpc::*, CreateProjectRequest, LayoutFormat, SetupRequest};
use miumiu_client::{Connection, MagpieOverride};
use plugin_config::RuntimePaths;
use std::{fs, os::fd::AsRawFd, path::Path, process::ExitStatus, time::Duration};
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout},
};

const HELPER: &str = env!("CARGO_BIN_EXE_miumiu");
const DRAIN: Duration = Duration::from_secs(10);

#[tokio::test]
async fn only_the_private_helper_invocation_is_accepted() {
    let (_dir, paths) = root();
    for args in [
        &[][..],
        &["chat"],
        &["service", "start"],
        &["reset"],
        &["--rpc-fd", "0"],
        &["--rpc-fd", "3", "extra"],
    ] {
        let output = timeout(
            DRAIN,
            Command::new(HELPER)
                .args(args)
                .env("MIUMIU_DAEMON_DATA_ROOT", &paths.root)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("expected --rpc-fd <fd>"));
    }
    assert!(!Path::new(&paths.state_dir).exists());
}

fn root() -> (tempfile::TempDir, RuntimePaths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
    (dir, paths)
}

fn spawn(paths: &RuntimePaths) -> SpawnedCore {
    let mut command = Command::new(HELPER);
    command.env("MAGPIE_ADDR", "http://127.0.0.1:1");
    let core = spawn_helper_command(paths, command).unwrap();
    let flags = unsafe { libc::fcntl(core.stream.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
    core
}

async fn connect(paths: &RuntimePaths) -> (Child, RpcClient) {
    let SpawnedCore { child, stream } = spawn(paths);
    let client = timeout(
        Duration::from_secs(30),
        RpcClient::connect(stream, &paths.root),
    )
    .await
    .unwrap()
    .unwrap_or_else(|error| panic!("{error}: {:?}", fs::read_to_string(&paths.daemon_log)));
    assert_eq!(child.id(), Some(client.pid()));
    (child, client)
}

async fn wait(child: &mut Child) -> ExitStatus {
    match timeout(DRAIN, child.wait()).await {
        Ok(result) => result.unwrap(),
        Err(_) => {
            child.kill().await.unwrap();
            panic!("helper failed to drain within watchdog budget");
        }
    }
}

async fn shutdown(mut child: Child, client: RpcClient) {
    let reply = timeout(DRAIN, client.request(Request::Shutdown))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(reply, Response::Unit));
    assert!(wait(&mut child).await.success());
}

fn choices() -> SetupRequest {
    SetupRequest {
        magpie: MagpieOverride {
            base_url: None,
            api_key: Some("isolated-fixture".into()),
            clear_api_key: false,
        },
        model: "codex/gpt-6.3-astra".into(),
        add_cua_mcp: false,
        cua_path: None,
    }
}

#[tokio::test]
async fn setup_ready_commands_streams_and_restart_share_one_durable_state() {
    let (_dir, paths) = root();
    let (child, client) = connect(&paths).await;
    assert!(matches!(client.initial_phase(), CorePhase::Setup { .. }));
    assert!(!Path::new(&paths.store_dir).exists());
    assert!(matches!(
        client.request(Request::Bootstrap).await,
        Err(RpcError::Unavailable(_))
    ));
    let mut bad = choices();
    bad.model.clear();
    assert!(matches!(
        client.request(Request::ApplySetup(bad)).await,
        Err(RpcError::InvalidInput(_))
    ));
    let Response::SetupStatus(status) = client.request(Request::SetupStatus).await.unwrap() else {
        panic!()
    };
    assert!(status.needs_setup);
    assert_eq!(
        client
            .probe_magpie(&Default::default())
            .await
            .unwrap()
            .connection,
        Connection::Unreachable
    );
    let mut server = mockito::Server::new_async().await;
    let models = server
        .mock("GET", mockito::Matcher::Any)
        .match_header("authorization", "Bearer isolated-fixture")
        .with_body(include_str!("../src/llm/magpie/models.json"))
        .expect_at_least(3)
        .create_async()
        .await;
    let mut setup = choices();
    setup.magpie.base_url = Some(server.url());
    let preview = client.probe_magpie(&setup.magpie).await.unwrap();
    assert_eq!(preview.connection, Connection::Online);
    assert!(preview.models.iter().any(|model| model.id == setup.model));
    assert!(!Path::new(&paths.config).exists());
    assert!(client.setup(&setup).await.unwrap().saved);
    assert_eq!(
        client.refresh_models().await.unwrap().connection,
        Connection::Online
    );
    assert_eq!(
        client
            .probe_magpie(&Default::default())
            .await
            .unwrap()
            .connection,
        Connection::Online
    );
    models.assert_async().await;
    let clear = MagpieOverride {
        clear_api_key: true,
        ..Default::default()
    };
    assert_ne!(
        client.probe_magpie(&clear).await.unwrap().connection,
        Connection::Online
    );
    let Response::Bootstrap(data) = client.request(Request::Bootstrap).await.unwrap() else {
        panic!()
    };
    assert_eq!(data.process_id, client.pid());
    assert_eq!(data.data_root, paths.root);
    assert!(data.chat_route.is_some() && !data.magpie.models.is_empty());
    assert!(!Path::new(&paths.run_dir).join("miumiu.pid").exists());
    assert!(!Path::new(&paths.state_dir)
        .join("memory-operator-v10.capability")
        .exists());

    let mut inbox = client
        .subscribe(StreamTopic::InboxWatch { from: None })
        .unwrap();
    let Some(StreamEvent::Inbox(initial)) = timeout(DRAIN, inbox.recv()).await.unwrap().unwrap()
    else {
        panic!()
    };
    assert!(initial.is_snapshot());
    let request = CreateProjectRequest {
        name: "fixture".into(),
        workspace_root: None,
        instructions: None,
    };
    let Response::Project(project) = client
        .request(Request::CreateProject(request))
        .await
        .unwrap()
    else {
        panic!()
    };
    let Some(StreamEvent::Inbox(delta)) = timeout(DRAIN, inbox.recv()).await.unwrap().unwrap()
    else {
        panic!()
    };
    assert_eq!(delta.previous, Some(initial.cursor));
    assert!(delta.data.hints.projects > initial.data.hints.projects);
    drop(inbox);

    let Response::SessionOpened(session_id) = client
        .request(Request::OpenSession(Open::default()))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        client
            .request(Request::SessionHistory {
                session_id,
                query: miumiu_client::HistoryQuery {
                    before: None,
                    limit: Some(129)
                },
            })
            .await,
        Err(RpcError::InvalidInput(_))
    ));
    let input = Input {
        receipt_id: uuid::Uuid::new_v4(),
        parts: vec![InputPart::Image(vec![0; MAX_MEDIA_BYTES + 1])],
        reply_to: None,
        when_busy: miumiu_client::WhenBusy::Queue,
        self_contained: true,
    };
    assert!(matches!(
        client.request(Request::SendInput { session_id, input }).await,
        Err(RpcError::InvalidInput(message)) if message.contains("media limit")
    ));
    let mut session = client
        .subscribe(StreamTopic::SessionWatch {
            session_id,
            from: None,
        })
        .unwrap();
    let Some(StreamEvent::Session(snapshot)) =
        timeout(DRAIN, session.recv()).await.unwrap().unwrap()
    else {
        panic!()
    };
    assert!(snapshot.is_snapshot());
    assert_eq!(snapshot.data.head.unwrap().id, session_id);
    drop(session);
    assert!(
        matches!(client.request(Request::GetSession {session_id}).await.unwrap(),Response::Session(s) if s.pending.is_empty())
    );
    assert_eq!(
        client.refresh_models().await.unwrap().connection,
        Connection::Online
    );
    assert!(
        matches!(client.request(Request::GetSettings).await.unwrap(),Response::Settings(s) if s.chat_route.is_some())
    );
    let put = || Request::PutLayout {
        format: LayoutFormat::try_from("layout.v1".to_owned()).unwrap(),
        expected_revision: 0,
        value: RawJson(br#"{"split":2}"#.to_vec()),
    };
    let Response::Revision(revision) = client.request(put()).await.unwrap() else {
        panic!()
    };
    assert!(
        matches!(client.request(put()).await,Err(RpcError::Conflict {revision:Some(current),..}) if current==revision)
    );
    shutdown(child, client).await;

    let (child, client) = connect(&paths).await;
    assert_eq!(client.initial_phase(), &CorePhase::Ready);
    assert!(
        matches!(client.request(Request::ListProjects).await.unwrap(),Response::Projects(v) if v[0].id==project.id)
    );
    assert!(
        matches!(client.request(Request::ReadLayout).await.unwrap(),Response::Layout {value,..} if value.0==br#"{"split":2}"#)
    );
    shutdown(child, client).await;
}

#[tokio::test]
async fn legacy_reset_requires_confirmation_and_retains_the_lease_through_setup() {
    let (_dir, paths) = root();
    paths.bootstrap_directories().unwrap();
    let legacy = Path::new(&paths.state_dir).join("mmdb-v9");
    fs::create_dir(&legacy).unwrap();
    fs::write(legacy.join("proof"), "keep").unwrap();
    let (child, client) = connect(&paths).await;
    assert!(matches!(client.initial_phase(), CorePhase::Recovery { .. }));
    assert!(matches!(
        client.request(Request::ResetState { confirm: false }).await,
        Err(RpcError::InvalidInput(_))
    ));
    assert!(legacy.is_dir());
    assert!(matches!(
        client.request(Request::SkipSetup).await,
        Err(RpcError::Unavailable(_))
    ));
    assert!(matches!(
        client
            .request(Request::ResetState { confirm: true })
            .await
            .unwrap(),
        Response::Phase(CorePhase::Setup { .. })
    ));
    let old = fs::read_dir(&paths.retired_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        fs::read_to_string(old.join("mmdb-v9/proof")).unwrap(),
        "keep"
    );
    assert!(!Path::new(&paths.store_dir).exists());
    let mut second = spawn(&paths);
    assert_eq!(wait(&mut second.child).await.code(), Some(EXIT_LEASE_BUSY));
    assert!(
        matches!(client.request(Request::SetupStatus).await.unwrap(),Response::SetupStatus(s) if s.needs_setup)
    );
    assert!(matches!(
        client.request(Request::SkipSetup).await.unwrap(),
        Response::Setup(_)
    ));
    assert!(
        matches!(client.request(Request::ListSessions).await.unwrap(),Response::Sessions(v) if v.is_empty())
    );
    assert!(client
        .request(Request::ResetState { confirm: true })
        .await
        .is_err());
    shutdown(child, client).await;
}

#[tokio::test]
async fn credit_is_per_stream_and_unsubscribe_ends_a_waiting_watch() {
    let (_dir, paths) = root();
    fs::write(&paths.config, r#"{"llm":{"routing":{}}}"#).unwrap();
    let SpawnedCore {
        mut child,
        mut stream,
    } = spawn(&paths);
    write_frame(
        &mut stream,
        &ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            data_root: paths.root,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_frame(&mut stream).await.unwrap(),
        ServerFrame::HelloAck {
            phase: CorePhase::Ready,
            ..
        }
    ));
    for stream_id in [1, 2] {
        write_frame(
            &mut stream,
            &ClientFrame::Subscribe {
                stream_id,
                topic: StreamTopic::InboxWatch { from: None },
            },
        )
        .await
        .unwrap();
    }
    write_frame(
        &mut stream,
        &ClientFrame::StreamCredit {
            stream_id: 2,
            permits: 1,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(DRAIN, read_frame(&mut stream))
            .await
            .unwrap()
            .unwrap(),
        ServerFrame::StreamItem { stream_id: 2, .. }
    ));
    write_frame(
        &mut stream,
        &ClientFrame::Request {
            id: 5,
            body: Request::ListProjects,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(DRAIN, read_frame(&mut stream))
            .await
            .unwrap()
            .unwrap(),
        ServerFrame::Response {
            id: 5,
            result: Ok(Response::Projects(_))
        }
    ));
    write_frame(&mut stream, &ClientFrame::Unsubscribe { stream_id: 1 })
        .await
        .unwrap();
    assert!(matches!(
        timeout(DRAIN, read_frame(&mut stream))
            .await
            .unwrap()
            .unwrap(),
        ServerFrame::StreamEnd {
            stream_id: 1,
            reason: StreamEndReason::Cancelled
        }
    ));
    drop(stream);
    assert!(wait(&mut child).await.success());
}

#[tokio::test]
async fn wrong_hello_never_opens_the_store() {
    let (_dir, paths) = root();
    for (protocol_version, data_root) in [
        (PROTOCOL_VERSION + 1, paths.root.clone()),
        (PROTOCOL_VERSION, "wrong".into()),
    ] {
        let SpawnedCore {
            mut child,
            mut stream,
        } = spawn(&paths);
        write_frame(
            &mut stream,
            &ClientFrame::Hello {
                protocol_version,
                data_root,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame(&mut stream).await.unwrap(),
            ServerFrame::Response {
                id: 0,
                result: Err(RpcError::InvalidInput(_))
            }
        ));
        assert_eq!(wait(&mut child).await.code(), Some(1));
    }
    assert!(!Path::new(&paths.store_dir).exists());
}

#[tokio::test]
async fn parent_close_drains_even_while_another_exec_child_is_alive() {
    let (_dir, paths) = root();
    let (mut child, client) = connect(&paths).await;
    client.request(Request::SkipSetup).await.unwrap();
    let mut sibling = Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    drop(client);
    assert!(wait(&mut child).await.success());
    assert!(sibling.try_wait().unwrap().is_none());
    sibling.kill().await.unwrap();
}

#[tokio::test]
async fn interrupt_and_terminate_both_drain() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let (_dir, paths) = root();
        let (mut child, client) = connect(&paths).await;
        client.request(Request::SkipSetup).await.unwrap();
        assert_eq!(unsafe { libc::kill(client.pid() as i32, signal) }, 0);
        assert!(wait(&mut child).await.success());
    }
}

#[tokio::test]
async fn killing_the_spawning_parent_releases_the_ready_core_and_store() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    // The nested invocation owns the helper. SIGKILL closes its endpoint
    // without Rust drops or any Shutdown command.
    if let Ok(root) = std::env::var("MIUMIU_RPC_TEST_PARENT") {
        let paths = RuntimePaths::resolve(&root);
        let (_child, client) = connect(&paths).await;
        client.request(Request::SkipSetup).await.unwrap();
        println!("helper-pid={}", client.pid());
        client.closed().await;
        return;
    }
    let (_dir, paths) = root();
    let mut parent = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "killing_the_spawning_parent_releases_the_ready_core_and_store",
            "--nocapture",
        ])
        .env("MIUMIU_RPC_TEST_PARENT", &paths.root)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(parent.stdout.take().unwrap()).lines();
    let pid = timeout(Duration::from_secs(30), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some((_, id)) = line.split_once("helper-pid=") {
                return id.trim().parse::<i32>().unwrap();
            }
        }
        panic!("test parent exited early")
    })
    .await
    .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    parent.kill().await.unwrap();
    timeout(DRAIN, async {
        while unsafe { libc::kill(pid, 0) } == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    })
    .await
    .expect("orphaned core survived parent SIGKILL");
    let (child, client) = connect(&paths).await;
    assert_eq!(client.initial_phase(), &CorePhase::Ready);
    shutdown(child, client).await;
}

#[tokio::test]
async fn watchdog_exits_even_if_the_runtime_owner_is_stuck_in_startup() {
    use std::os::unix::{fs::OpenOptionsExt, net::UnixStream};
    let (_dir, paths) = root();
    // A FIFO with a live, silent writer holds the main thread inside config
    // loading. The independent socket reader must still notice EOF.
    let config = std::ffi::CString::new(paths.config.as_str()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(config.as_ptr(), 0o600) }, 0);
    let (parent, peer) = UnixStream::pair().unwrap();
    parent.set_nonblocking(true).unwrap();
    let mut stream = tokio::net::UnixStream::from_std(parent).unwrap();
    let fd = peer.as_raw_fd();
    fs::create_dir_all(&paths.run_dir).unwrap();
    let mut command = Command::new(HELPER);
    command
        .arg("--rpc-fd")
        .arg(fd.to_string())
        .env("MIUMIU_DAEMON_DATA_ROOT", &paths.root)
        .env("MIUMIU_RPC_WATCHDOG_MS", "200")
        .stderr(fs::File::create(&paths.daemon_log).unwrap())
        .kill_on_drop(true);
    // SAFETY: only change the live peer descriptor in the forked child.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(peer);
    write_frame(
        &mut stream,
        &ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            data_root: paths.root,
        },
    )
    .await
    .unwrap();
    let _silent = timeout(DRAIN, async {
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&paths.config)
            {
                Ok(file) => return file,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                    sleep(Duration::from_millis(10)).await
                }
                Err(error) => panic!("opening FIFO: {error}"),
            }
        }
    })
    .await
    .unwrap();
    drop(stream);
    let result = timeout(Duration::from_secs(4), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.code(), Some(1));
    assert!(fs::read_to_string(paths.daemon_log)
        .unwrap()
        .contains("watchdog expired after 200ms"));
}

#[tokio::test]
async fn an_unknown_feature_fails_startup_without_offering_a_reset() {
    let (_dir, paths) = root();
    let config = serde_json::json!({
        "llm":{"routing":{}},
        "agents":{"defaultProfile":"reader","profiles":{
            "reader":{"id":"reader","revision":1,"features":[{"feature":"workspace/reed"}]}
        }}
    });
    fs::write(&paths.config, config.to_string()).unwrap();
    let SpawnedCore { mut child, stream } = spawn(&paths);
    assert!(RpcClient::connect(stream, paths.root).await.is_err());
    assert_eq!(wait(&mut child).await.code(), Some(1));
    assert!(fs::read_to_string(paths.daemon_log)
        .unwrap()
        .contains("workspace/reed"));
    assert!(!Path::new(&paths.store_dir).exists());
}
