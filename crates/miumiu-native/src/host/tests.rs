use super::*;
use miumiu_client::rpc::{read_frame, write_frame, ClientFrame, ServerFrame};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{duplex, AsyncReadExt, DuplexStream};
use tokio::sync::mpsc;

fn peer(phase: CorePhase) -> Starting {
    let (client, mut server) = duplex(2048);
    tokio::spawn(async move {
        hello(&mut server, phase).await;
        assert!(matches!(
            read_frame(&mut server).await,
            Ok(ClientFrame::Request {
                body: Request::Shutdown,
                ..
            })
        ));
        write_frame(
            &mut server,
            &ServerFrame::Response {
                id: 1,
                result: Ok(Response::Unit),
            },
        )
        .await
        .unwrap();
    });
    Starting::transport(client, "root".into())
}

async fn hello(server: &mut DuplexStream, phase: CorePhase) {
    let ClientFrame::Hello {
        protocol_version,
        data_root,
    } = read_frame(server).await.unwrap()
    else {
        panic!("missing hello")
    };
    write_frame(
        server,
        &ServerFrame::HelloAck {
            protocol_version,
            data_root,
            pid: 42,
            phase,
        },
    )
    .await
    .unwrap();
}

fn scripted(
    launch: impl Fn(usize) -> Result<Starting, Failure> + Send + Sync + 'static,
) -> (Arc<LocalDaemonHost>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let host = LocalDaemonHost::new(
        "run/daemon.log".into(),
        Arc::new(move || launch(count.fetch_add(1, Ordering::SeqCst))),
    );
    (Arc::new(host), calls)
}

#[tokio::test]
async fn cold_busy_is_terminal_but_a_handoff_retries_once() {
    let (host, calls) = scripted(|n| {
        if n < 2 {
            Err(Failure::Busy)
        } else {
            Ok(peer(CorePhase::Ready))
        }
    });
    let status = serde_json::to_value(host.start(false).await.unwrap()).unwrap();
    assert_eq!(status["failureKind"], "busy");
    assert!(host.connection().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(host.start(true).await.unwrap().phase, "ready");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn permanent_busy_exhausts_the_handoff_and_other_exits_never_retry() {
    let (host, calls) = scripted(|_| Err(Failure::Busy));
    assert_eq!(host.start(true).await.unwrap().phase, "failed");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let (host, calls) = scripted(|_| Err(Failure::Exit("exit status: 1".into())));
    let status = host.start(true).await.unwrap();
    assert!(matches!(status.failure_kind, Some(FailureKind::Exit)));
    assert_eq!(status.reason.as_deref(), Some("exit status: 1"));
    assert_eq!(status.log_path.as_deref(), Some("run/daemon.log"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

fn controlled() -> (Arc<LocalDaemonHost>, mpsc::UnboundedReceiver<DuplexStream>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (host, _) = scripted(move |_| {
        let (parent, server) = duplex(2048);
        tx.send(server).unwrap();
        Ok(Starting::transport(parent, "root".into()))
    });
    (host, rx)
}

#[tokio::test]
async fn cancelling_one_waiter_keeps_the_shared_start_and_crash_is_terminal() {
    let (host, mut peers) = controlled();
    let waiter = host.clone();
    let first = tokio::spawn(async move { waiter.connection().await });
    let mut server = peers.recv().await.unwrap();
    first.abort();
    hello(&mut server, CorePhase::Ready).await;
    let (a, b) = tokio::join!(host.connection(), host.connection());
    assert_eq!(a.unwrap().generation, b.unwrap().generation);
    let mut state = host.state.subscribe();
    drop(server);
    drop(
        timeout(
            Duration::from_secs(2),
            state.wait_for(|s| matches!(s.stage, Stage::Failed(_))),
        )
        .await
        .unwrap()
        .unwrap(),
    );
    assert!(host.connection().await.is_err());
    assert_eq!(host.status().phase, "failed");
    assert!(peers.try_recv().is_err());
}

#[tokio::test]
async fn shutdown_during_spawning_closes_the_socket_and_fences_new_work() {
    let (host, mut peers) = controlled();
    let waiter = host.clone();
    let first = tokio::spawn(async move { waiter.connection().await });
    let mut server = peers.recv().await.unwrap();
    let _: ClientFrame = read_frame(&mut server).await.unwrap();
    host.shutdown().await.unwrap();
    assert!(first.await.unwrap().is_err());
    assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(host.status().phase, "idle");
    assert!(host.connection().await.is_err());
    assert!(peers.try_recv().is_err());
}

#[tokio::test]
async fn restart_reaps_before_replacement_and_rejects_old_phase_callbacks() {
    let (host, calls) = scripted(|_| {
        Ok(peer(CorePhase::Setup {
            reason: "test".into(),
        }))
    });
    let old = host.connection().await.unwrap();
    let next = host.start(true).await.unwrap();
    assert_eq!(next.generation, old.generation + 1);
    assert!(!old.current());
    old.configured(CorePhase::Ready);
    assert_eq!(host.status().phase, "setup");
    host.connection()
        .await
        .unwrap()
        .configured(CorePhase::Ready);
    assert_eq!(host.status().phase, "ready");
    let (a, b) = tokio::join!(host.shutdown(), host.shutdown());
    a.unwrap();
    b.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
