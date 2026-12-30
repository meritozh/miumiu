use super::*;
use miumiu_core::permission::RuntimeMode;
use serde::de::DeserializeOwned;
use std::io::ErrorKind;

#[test]
fn pinned_agent_json() {
    let value = serde_json::json!({"kind":"pinned","model":"m","reasoningEffort":"high"});
    let agent: crate::Agent = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(agent).unwrap(), value);
}

#[track_caller]
fn round_trip<T: Serialize + DeserializeOwned>(frame: T) {
    let bytes = postcard::to_allocvec(&frame).unwrap();
    let (decoded, rest) = postcard::take_from_bytes::<T>(&bytes).unwrap();
    assert!(rest.is_empty());
    assert_eq!(postcard::to_allocvec(&decoded).unwrap(), bytes);
}

fn format() -> crate::LayoutFormat {
    "desktop.v1".to_owned().try_into().unwrap()
}

fn profile() -> Profile {
    Profile {
        id: "test".into(),
        driver: Driver::Grok(Launch::default(), AcpModes::default()),
    }
}

#[test]
fn all_client_frames_and_commands() {
    use Request::*;
    let id = Uuid::nil();
    let stream_id = 42;
    round_trip(ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        data_root: "/root".into(),
    });
    round_trip(ClientFrame::Cancel { id: 1 });
    for topic in [
        StreamTopic::SessionWatch {
            session_id: id,
            from: Some(crate::Cursor {
                era: "era".into(),
                cursor: 3,
            }),
        },
        StreamTopic::InboxWatch { from: None },
    ] {
        round_trip(ClientFrame::Subscribe { stream_id, topic });
    }
    round_trip(ClientFrame::StreamCredit {
        stream_id,
        permits: 1,
    });
    round_trip(ClientFrame::Unsubscribe { stream_id });
    let commands = [
        Shutdown,
        ResetState { confirm: true },
        SetupStatus,
        ApplySetup(crate::SetupRequest {
            magpie: Default::default(),
            model: "test".into(),
            add_cua_mcp: true,
            cua_path: Some("/bin/test".into()),
        }),
        SkipSetup,
        Bootstrap,
        GetSettings,
        UpdateSettings(SettingsPatch {
            keymap: Some(Some(RawJson(b"[]".to_vec()))),
            language: Some(Language::En),
            workspace_root: Some(None),
            magpie: Some(crate::MagpieOverride {
                base_url: Some(String::new()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ProbeMagpie(Default::default()),
        RefreshModels,
        ListProfiles,
        SaveProfile(profile()),
        ListCandidates,
        ListProjects,
        CreateProject(crate::CreateProjectRequest {
            name: "p".into(),
            workspace_root: None,
            instructions: None,
        }),
        UpdateProject {
            id: "p".into(),
            expected_revision: 2,
            patch: ProjectPatch {
                instructions: Some(None),
                ..Default::default()
            },
        },
        DeleteProject {
            id: "p".into(),
            expected_revision: 3,
        },
        ReadLayout,
        PutLayout {
            format: format(),
            expected_revision: 0,
            value: RawJson(br#"{"v":1}"#.to_vec()),
        },
        DeleteLayout {
            expected_revision: 1,
        },
        WorkspaceFiles(Default::default()),
        ListSessions,
        SearchSessions(crate::SessionSearchQuery {
            query: "dep".into(),
            limit: None,
        }),
        SearchSessions(crate::SessionSearchQuery {
            query: "deploy".into(),
            limit: Some(20),
        }),
        OpenSession(Open {
            fork: Some(crate::ForkRequest {
                session: id,
                at: None,
            }),
            options: Some(Options {
                memory: crate::SessionMemory::Off,
                agent: Agent::Pinned {
                    model: "m".into(),
                    reasoning_effort: Some(miumiu_core::llm::ReasoningEffort::High),
                },
                ..Default::default()
            }),
        }),
        SessionCapabilities {
            session_id: SessionId(id),
        },
        GetSession { session_id: id },
        SetSessionTitle {
            session_id: id,
            title: None,
        },
        SessionHistory {
            session_id: id,
            query: crate::HistoryQuery {
                before: None,
                limit: Some(42),
            },
        },
        SendInput {
            session_id: id,
            input: Input {
                receipt_id: id,
                parts: vec![
                    InputPart::Text("你好".into()),
                    InputPart::Image(vec![0, 255]),
                    InputPart::File {
                        name: "file".into(),
                        path: "path".into(),
                    },
                ],
                reply_to: None,
                when_busy: crate::WhenBusy::Queue,
                self_contained: true,
            },
        },
        WithdrawInput {
            session_id: id,
            receipt_id: id,
        },
        StopTurn { session_id: id },
        ChangeMode {
            session_id: id,
            mode: Default::default(),
        },
        SetAgentOption {
            session_id: id,
            option: "fast".into(),
            value: Some(miumiu_core::AgentOptionValue::Toggle(false)),
        },
        PreviewPurge { session_id: id },
        PurgeSession {
            session_id: id,
            digest: "digest".into(),
        },
        ReadSessionBlob {
            session_id: id,
            key: "key".into(),
        },
        SubmitGate {
            id,
            command: GateCommand::Answer {
                revision: 1,
                answer: crate::Answer::DeclineWithReason("Ask before writing".into()),
            },
        },
        SubmitGate {
            id,
            command: GateCommand::Answer {
                revision: 1,
                answer: crate::Answer::Accept,
            },
        },
        SubmitGate {
            id,
            command: GateCommand::Resolve {
                evidence: "done".into(),
                resolution: crate::Resolution::Applied,
            },
        },
        ListMemories(Default::default()),
        GetMemory { id },
        Remember(crate::Remember {
            operation: id,
            class: crate::MemoryClass::Feedback,
            scope: crate::Scope::Global,
            text: "t".into(),
        }),
        ConfirmMemory {
            id,
            operation: id,
            expected_revision: 4,
            text: None,
        },
        UndoMerge {
            id,
            body: crate::UndoMerge {
                operation: id,
                expected_revision: 5,
            },
        },
        ReviseMemory {
            id,
            body: crate::Revise {
                operation: id,
                expected_revision: 4,
                text: "r".into(),
            },
        },
        ForgetMemory {
            id,
            body: crate::Forget {
                operation: id,
                expected_revision: 4,
            },
        },
        ClearMemory,
    ];
    for body in commands {
        round_trip(ClientFrame::Request { id: u64::MAX, body });
    }
}

fn gateway() -> crate::Gateway {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../fixtures/desktop.json")).unwrap();
    serde_json::from_value(fixture["bootstrap"]["magpie"].clone()).unwrap()
}

fn settings() -> Settings {
    Settings {
        appearance: "system".into(),
        language: Language::Zh,
        keymap: Some(RawJson(b"[]".to_vec())),
        workspace_root: "/".into(),
        chat_route: None,
        magpie: crate::MagpieSettingsView {
            base_url: None,
            api_key_masked: None,
        },
        data_root: "/root".into(),
    }
}

fn entry() -> Entry {
    Entry {
        seq: 1,
        turn: 1,
        at_ms: 7,
        content: RawJson(br#"{"kind":"model","arguments":{"x":4}}"#.to_vec()),
    }
}

fn session() -> Session {
    let id = Uuid::nil();
    Session {
        head: crate::Head {
            id,
            parent: None,
            project_id: None,
            workspace_root: "/".into(),
            agent: "a".into(),
            route: Some(crate::SessionRoute {
                binding: crate::RouteBinding::Pinned,
                model: "m".into(),
                reasoning_effort: None,
            }),
            ceiling: Default::default(),
            memory: true,
            forked_from: Some(crate::Fork { session: id, at: 0 }),
            epoch: 0,
            visible_from: 1,
        },
        root: id,
        title: None,
        mode: Default::default(),
        through: 0,
        last_turn: 0,
        state: Some(crate::TurnState::Ended(crate::Outcome::Completed)),
        pending: vec![],
        last_activity_ms: 0,
        expired_at_ms: None,
        agent_options: Default::default(),
        recovery_blocked: false,
    }
}

#[test]
fn all_response_payloads() {
    let id = Uuid::nil();
    let memory = crate::Memory {
        id,
        class: crate::MemoryClass::Project,
        revision: 2,
        tier: crate::Tier::OwnerStated,
        scope: crate::Scope::Project("p".into()),
        text: "m".into(),
        forgotten: false,
        revised_at_ms: 1,
        merges: vec![Uuid::from_u128(1)],
        sources: vec![crate::Source {
            session: id,
            seq: 1,
        }],
    };
    let project = Project {
        revision: 1,
        id: "p".into(),
        name: "p".into(),
        workspace_root: None,
        instructions: None,
        created_at_ts: 0,
        updated_at_ts: 1,
    };
    let responses = [
        Response::Unit,
        Response::Phase(CorePhase::Ready),
        Response::SetupStatus(SetupStatus {
            data_root: "/".into(),
            needs_setup: true,
            appearance: "system".into(),
            language: Language::System,
        }),
        Response::Setup(crate::SetupResponse {
            saved: true,
            restart_required: false,
        }),
        Response::Bootstrap(Box::new(Bootstrap {
            runtime_modes: RuntimeMode::ALL.to_vec(),
            process_id: 1,
            data_root: "/".into(),
            workspace_root: "/".into(),
            features: vec![],
            projects: vec![],
            sessions: vec![session()],
            magpie: gateway(),
            chat_route: None,
        })),
        Response::Settings(settings()),
        Response::SettingsUpdated {
            saved: true,
            restart_required: true,
            settings: settings(),
        },
        Response::Gateway(gateway()),
        Response::Profiles(vec![profile()]),
        Response::Candidates(vec![Candidate {
            id: "a".into(),
            modes: DriverModes::Runtime(RuntimeMode::ALL.to_vec()),
        }]),
        Response::Projects(vec![]),
        Response::Project(project),
        Response::Revision(5),
        Response::Layout {
            format: format(),
            revision: 3,
            value: RawJson(b"null".to_vec()),
        },
        Response::WorkspaceFiles(crate::WorkspaceFiles {
            files: vec!["a".into()],
        }),
        Response::Sessions(vec![]),
        Response::SessionSearch(crate::SessionSearch {
            hits: vec![crate::SessionSearchHit {
                session_id: id,
                title_match: true,
                excerpt: None,
            }],
            truncated: false,
        }),
        Response::SessionOpened(id),
        Response::SessionCapabilities(serde_json::from_value(
            serde_json::from_str::<serde_json::Value>(include_str!("../../fixtures/desktop.json"))
                .unwrap()["capabilities"].clone(),
        ).unwrap()),
        Response::Session(session()),
        Response::History {
            entries: vec![entry()],
            before: None,
        },
        Response::Receipt(Receipt::Accepted { seq: 1 }),
        Response::ModeChange(ModeChange::NeedsBranch {
            mode: Default::default(),
        }),
        Response::Purge(crate::Purge {
            root: id,
            sessions: vec![id],
            forks: vec![],
            memories: [(id, 5)].into(),
            blocked: vec![],
            digest: "x".into(),
            visibility_epoch: 1,
            purged: false,
        }),
        Response::Blob(vec![255, 0]),
        Response::Memories(crate::MemoryPage {
            distillation: crate::DistillationState::Active(crate::DistillationHealth {
                last_success_ms: Some(100),
                failure: Some(crate::DistillationFailure {
                    since_ms: 200,
                    kind: crate::DistillationErrorKind::Service,
                    sessions: 2,
                    next_retry_ms: 60_200,
                }),
            }),
            memories: vec![memory.clone()],
            next: None,
        }),
        Response::MemoryDetail {
            memory: memory.clone(),
            merged: vec![crate::MergedMemory {
                memory: crate::Memory {
                    id: memory.merges[0],
                    merges: vec![],
                    ..memory.clone()
                },
                current: false,
            }],
            evidence: vec![Evidence::Available(entry()), Evidence::Expired(3)],
        },
        Response::Memory(memory),
        Response::Cleared(3),
    ];
    for response in responses {
        round_trip(ServerFrame::Response {
            id: 1,
            result: Ok(response),
        });
    }
}

#[test]
fn handshake_stream_events_and_structured_errors() {
    let id = Uuid::nil();
    for phase in [
        CorePhase::Setup {
            reason: "setup".into(),
        },
        CorePhase::Recovery {
            reason: "recover".into(),
        },
        CorePhase::Ready,
    ] {
        round_trip(ServerFrame::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            data_root: "/".into(),
            pid: 1,
            phase,
        });
    }
    for error in [
        RpcError::NotFound("missing".into()),
        RpcError::Denied("denied".into()),
        RpcError::Gone("gone".into()),
        RpcError::Conflict {
            message: "stale".into(),
            revision: Some(42),
        },
        RpcError::InvalidInput("invalid".into()),
        RpcError::Unavailable("down".into()),
        RpcError::Internal("internal".into()),
    ] {
        round_trip(ServerFrame::Response {
            id: 2,
            result: Err(error),
        });
    }
    for reason in [
        StreamEndReason::Finished,
        StreamEndReason::Cancelled,
        StreamEndReason::Error(RpcError::Gone("expired".into())),
    ] {
        round_trip(ServerFrame::StreamEnd {
            stream_id: 7,
            reason,
        });
    }
    for item in [
        StreamEvent::Session(crate::Frame {
            era: "e".into(),
            cursor: 1,
            previous: None,
            data: SessionUpdate {
                head: Some(session().head),
                entries: vec![entry()],
                draft: Some(crate::Draft {
                    turn: 1,
                    text: "a".into(),
                }),
            },
        }),
        StreamEvent::Inbox(crate::Frame {
            era: "e".into(),
            cursor: 2,
            previous: Some(1),
            data: InboxUpdate {
                gates: vec![Gate {
                    id,
                    root: id,
                    session: id,
                    turn: 1,
                    revision: 2,
                    ask: Ask::Question { text: "?".into() },
                    closed: false,
                }],
                hints: Default::default(),
            },
        }),
    ] {
        round_trip(ServerFrame::StreamItem { stream_id: 7, item });
    }
}

#[tokio::test]
async fn rejects_oversize_before_reading_body_or_writing_header_and_rejects_trailing_bytes() {
    let mut bytes = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes().to_vec();
    assert_eq!(
        read_frame::<ServerFrame>(&mut &bytes[..])
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
    bytes.clear();
    let big = ServerFrame::Response {
        id: 1,
        result: Ok(Response::Blob(vec![0; MAX_FRAME_BYTES + 1])),
    };
    assert!(write_frame(&mut bytes, &big).await.is_err());
    assert!(bytes.is_empty());
    write_frame(&mut bytes, &Response::Unit).await.unwrap();
    assert_eq!(&bytes[..4], &1u32.to_le_bytes());
    bytes[0] += 1;
    bytes.push(0);
    assert!(read_frame::<Response>(&mut &bytes[..]).await.is_err());
    assert!(postcard::to_allocvec(&RawJson(vec![255])).is_err());
    assert!(postcard::from_bytes::<RawJson>(&[1, 255]).is_err());
}

use tokio::{
    io::{duplex, DuplexStream},
    time::{timeout, Duration},
};

async fn handshake(server: &mut DuplexStream, protocol_version: u32, root: &str) {
    assert!(
        matches!(read_frame(server).await.unwrap(), ClientFrame::Hello { protocol_version: PROTOCOL_VERSION, data_root } if data_root == "root")
    );
    write_frame(
        server,
        &ServerFrame::HelloAck {
            protocol_version,
            data_root: root.into(),
            pid: 3,
            phase: CorePhase::Ready,
        },
    )
    .await
    .unwrap();
}

async fn pair() -> (RpcClient, DuplexStream) {
    let (stream, mut server) = duplex(64);
    let (client, _) = tokio::join!(
        RpcClient::connect(stream, "root"),
        handshake(&mut server, PROTOCOL_VERSION, "root")
    );
    (client.unwrap(), server)
}

#[tokio::test]
async fn rejects_wrong_version_and_data_root() {
    for (version, root) in [(PROTOCOL_VERSION - 1, "root"), (PROTOCOL_VERSION, "foreign")] {
        let (stream, mut server) = duplex(64);
        let (client, _) = tokio::join!(
            RpcClient::connect(stream, "root"),
            handshake(&mut server, version, root)
        );
        assert!(matches!(client, Err(RpcError::InvalidInput(_))));
    }
}

async fn next(server: &mut DuplexStream) -> ClientFrame {
    timeout(Duration::from_secs(2), read_frame(server))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn replies_can_arrive_out_of_order_and_dropped_requests_cancel_once() {
    let (client, mut server) = pair().await;
    let mut first = Box::pin(client.request(Request::ListSessions));
    let mut second = Box::pin(client.request(Request::ReadLayout));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    let ClientFrame::Request { id: a, .. } = next(&mut server).await else {
        panic!()
    };
    let ClientFrame::Request { id: b, .. } = next(&mut server).await else {
        panic!()
    };
    assert_ne!(a, b);
    write_frame(
        &mut server,
        &ServerFrame::Response {
            id: b,
            result: Ok(Response::Revision(7)),
        },
    )
    .await
    .unwrap();
    assert!(matches!(second.await, Ok(Response::Revision(7))));
    drop(first);
    assert!(matches!(next(&mut server).await, ClientFrame::Cancel {id} if id == a));
    drop(client);
    assert_eq!(
        read_frame::<ServerFrame>(&mut server)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::UnexpectedEof
    );
}

#[tokio::test]
async fn stalled_consumer_leaves_control_live_and_drop_unsubscribes() {
    let (client, mut server) = pair().await;
    let mut stream = client
        .subscribe(StreamTopic::InboxWatch { from: None })
        .unwrap();
    let ClientFrame::Subscribe { stream_id, .. } = next(&mut server).await else {
        panic!()
    };
    assert!(futures::poll!(Box::pin(stream.recv())).is_pending());
    assert!(futures::poll!(Box::pin(stream.recv())).is_pending());
    assert!(
        matches!(next(&mut server).await, ClientFrame::StreamCredit {stream_id:s,permits:1} if s==stream_id)
    );
    let item = StreamEvent::Inbox(crate::Frame {
        era: "e".into(),
        cursor: 1,
        previous: None,
        data: InboxUpdate {
            gates: vec![],
            hints: Default::default(),
        },
    });
    write_frame(&mut server, &ServerFrame::StreamItem { stream_id, item })
        .await
        .unwrap();
    let mut control = Box::pin(client.request(Request::StopTurn {
        session_id: Uuid::nil(),
    }));
    assert!(futures::poll!(&mut control).is_pending());
    let ClientFrame::Request {
        id,
        body: Request::StopTurn { .. },
    } = next(&mut server).await
    else {
        panic!("unexpected extra credit")
    };
    write_frame(
        &mut server,
        &ServerFrame::Response {
            id,
            result: Ok(Response::Unit),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), control).await.unwrap(),
        Ok(Response::Unit)
    ));
    assert!(matches!(
        stream.recv().await,
        Ok(Some(StreamEvent::Inbox(_)))
    ));
    drop(stream);
    assert!(
        matches!(next(&mut server).await,ClientFrame::Unsubscribe{stream_id:s} if s==stream_id)
    );
}

#[tokio::test]
async fn disconnect_fails_ambiguous_and_pending_writes_without_retry() {
    let (client, mut server) = pair().await;
    let mut first = Box::pin(client.request(Request::ClearMemory));
    let mut second = Box::pin(client.request(Request::SkipSetup));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    assert!(matches!(
        next(&mut server).await,
        ClientFrame::Request {
            body: Request::ClearMemory,
            ..
        }
    ));
    assert!(matches!(
        next(&mut server).await,
        ClientFrame::Request {
            body: Request::SkipSetup,
            ..
        }
    ));
    drop(server);
    timeout(Duration::from_secs(2), client.closed())
        .await
        .unwrap();
    for reply in [
        first.await,
        second.await,
        client.request(Request::ClearMemory).await,
    ] {
        assert!(matches!(reply, Err(RpcError::Unavailable(_))));
    }
}

#[tokio::test]
async fn subscriptions_cannot_reserve_the_last_control_slot() {
    let (client, mut server) = pair().await;
    let mut subscriptions = Vec::new();
    // Do not read the socket while filling the subscription queue.
    while let Ok(stream) = client.subscribe(StreamTopic::InboxWatch { from: None }) {
        subscriptions.push(stream);
        assert!(subscriptions.len() <= 128);
    }
    assert!(!subscriptions.is_empty());
    let mut stop = Box::pin(client.request(Request::Shutdown));
    assert!(futures::poll!(&mut stop).is_pending());
    // At most a frame already in flight can precede the shutdown.
    let mut frame = next(&mut server).await;
    if matches!(frame, ClientFrame::Subscribe { .. }) {
        frame = next(&mut server).await;
    }
    let ClientFrame::Request {
        id,
        body: Request::Shutdown,
    } = frame
    else {
        panic!("stream queue starved shutdown")
    };
    write_frame(
        &mut server,
        &ServerFrame::Response {
            id,
            result: Ok(Response::Unit),
        },
    )
    .await
    .unwrap();
    assert!(matches!(stop.await, Ok(Response::Unit)));
}

#[tokio::test]
async fn local_encoding_errors_leave_pending_and_future_requests_live() {
    let (client, mut server) = pair().await;
    let mut pending = Box::pin(client.request(Request::ListSessions));
    assert!(futures::poll!(&mut pending).is_pending());
    let ClientFrame::Request { id, .. } = next(&mut server).await else {
        panic!()
    };
    for request in [
        Request::SendInput {
            session_id: Uuid::nil(),
            input: Input {
                receipt_id: Uuid::nil(),
                parts: vec![InputPart::Image(vec![0; MAX_FRAME_BYTES])],
                reply_to: None,
                when_busy: crate::WhenBusy::Queue,
                self_contained: true,
            },
        },
        Request::PutLayout {
            format: format(),
            expected_revision: 0,
            value: RawJson(vec![255]),
        },
    ] {
        assert!(matches!(
            client.request(request).await,
            Err(RpcError::InvalidInput(_))
        ));
    }
    let mut later = Box::pin(client.request(Request::ReadLayout));
    assert!(futures::poll!(&mut later).is_pending());
    let ClientFrame::Request {
        id: other,
        body: Request::ReadLayout,
    } = next(&mut server).await
    else {
        panic!()
    };
    for id in [id, other] {
        write_frame(
            &mut server,
            &ServerFrame::Response {
                id,
                result: Ok(Response::Unit),
            },
        )
        .await
        .unwrap();
    }
    assert!(matches!(pending.await, Ok(Response::Unit)));
    assert!(matches!(later.await, Ok(Response::Unit)));
}

#[tokio::test]
async fn oversized_reply_and_terminal_error_preserve_ids_and_framing() {
    let mut bytes = Vec::new();
    EncodedFrame::response(1, Ok(Response::Blob(vec![0; MAX_FRAME_BYTES])))
        .write(&mut bytes)
        .await
        .unwrap();
    EncodedFrame::stream_end(
        2,
        StreamEndReason::Error(RpcError::Internal("x".repeat(MAX_FRAME_BYTES))),
    )
    .write(&mut bytes)
    .await
    .unwrap();
    EncodedFrame::response(3, Ok(Response::Unit))
        .write(&mut bytes)
        .await
        .unwrap();
    let mut reader = bytes.as_slice();
    assert!(matches!(
        read_frame(&mut reader).await.unwrap(),
        ServerFrame::Response {
            id: 1,
            result: Err(RpcError::Internal(_))
        }
    ));
    assert!(matches!(
        read_frame(&mut reader).await.unwrap(),
        ServerFrame::StreamEnd {
            stream_id: 2,
            reason: StreamEndReason::Error(RpcError::Internal(_))
        }
    ));
    assert!(matches!(
        read_frame(&mut reader).await.unwrap(),
        ServerFrame::Response {
            id: 3,
            result: Ok(Response::Unit)
        }
    ));
}

#[test]
fn approval_details_round_trip_with_both_grant_scopes() {
    for session_grant in [false, true] {
        round_trip(Ask::Approval {
            call: Uuid::nil(),
            description: "Run".into(),
            request: Some(ApprovalRequest {
                kind: RequestKind::Command,
                action: "shell".into(),
                body: Some(ApprovalBody::Command("ls".into())),
                paths: vec!["/work".into()],
                reason: ApprovalReason::AgentRequest,
            }),
            session_grant,
        });
    }
}
