use super::{dispatch, internal, phase::Core, subscriptions::Subscription, Composition};
use crate::composition::reset::StateLease;
use anyhow::{ensure, Result};
use miumiu_client::rpc::{
    read_frame, write_frame, ClientFrame, EncodedFrame, Request, Response, RpcError, ServerFrame,
    StreamEndReason, PROTOCOL_VERSION,
};
use plugin_config::RuntimePaths;
use std::{collections::HashMap, io, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

const MAX_ACTIVE: usize = 128;

pub(super) async fn serve<S>(
    mut stream: S,
    paths: &RuntimePaths,
    lease: &StateLease<'_>,
    stop: CancellationToken,
    start: impl std::future::Future<Output = Result<Core>>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let _guard = stop.clone().drop_guard();
    let hello = tokio::select! {
        _ = stop.cancelled() => return Ok(()),
        frame = receive(&mut stream) => frame?,
    };
    let Some(hello) = hello else { return Ok(()) };
    if !matches!(
        hello,
        ClientFrame::Hello { protocol_version: PROTOCOL_VERSION, data_root } if data_root == paths.root
    ) {
        let error = RpcError::InvalidInput("RPC version or data root mismatch".into());
        write_frame(
            &mut stream,
            &ServerFrame::Response {
                id: 0,
                result: Err(error),
            },
        )
        .await?;
        anyhow::bail!("invalid RPC handshake");
    }

    // Never cancel a partial read/write to service another frame. Independent
    // pumps keep EOF and Shutdown observable during startup and slow calls.
    let (reader, writer) = tokio::io::split(stream);
    let (incoming, mut frames) = mpsc::channel(MAX_ACTIVE);
    let reader = tokio::spawn(read_loop(reader, incoming, stop.clone()));
    let (control, replies) = mpsc::channel(MAX_ACTIVE);
    let (events, items) = mpsc::channel(1);
    let writer = tokio::spawn(write_loop(writer, replies, items, stop.clone()));
    let mut core = start.await?;
    let mut session = Session::new(control.clone(), events);
    let served = session
        .run(&mut core, paths, lease, &mut frames, &stop)
        .await;
    stop.cancel();
    session.tasks.shutdown().await;
    drop(session);
    let shutdown = reader.await;
    let drained = core.shutdown().await;
    if let Ok(Ok(Some(id))) = shutdown {
        let result = drained
            .as_ref()
            .map(|_| Response::Unit)
            .map_err(|e| internal("shutdown", e));
        let _ = control.send(EncodedFrame::response(id, result)).await;
        drop(control);
        writer.await??;
    } else {
        writer.abort();
        if let Ok(result) = writer.await {
            result?;
        }
    }
    shutdown??;
    served?;
    drained
}

async fn receive(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<ClientFrame>> {
    match read_frame(reader).await {
        Ok(frame) => Ok(Some(frame)),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

async fn read_loop(
    mut reader: impl AsyncRead + Unpin,
    incoming: mpsc::Sender<ClientFrame>,
    stop: CancellationToken,
) -> Result<Option<u64>> {
    let _guard = stop.clone().drop_guard();
    loop {
        let frame = tokio::select! {
            _ = stop.cancelled() => return Ok(None),
            frame = receive(&mut reader) => frame?,
        };
        match frame {
            None => return Ok(None),
            Some(ClientFrame::Request {
                id,
                body: Request::Shutdown,
            }) => return Ok(Some(id)),
            Some(frame) => incoming
                .try_send(frame)
                .map_err(|_| anyhow::anyhow!("RPC input queue unavailable"))?,
        }
    }
}

async fn write_loop(
    mut writer: impl AsyncWrite + Unpin,
    mut control: mpsc::Receiver<EncodedFrame>,
    mut events: mpsc::Receiver<EncodedFrame>,
    stop: CancellationToken,
) -> io::Result<()> {
    let _guard = stop.drop_guard();
    loop {
        let frame = tokio::select! {
            biased;
            frame = control.recv() => match frame {Some(frame) => frame, None => return Ok(())},
            Some(frame) = events.recv() => frame,
        };
        frame.write(&mut writer).await?;
    }
}

enum Finished {
    Call(u64),
    Stream(u64),
}

struct Session {
    control: mpsc::Sender<EncodedFrame>,
    events: mpsc::Sender<EncodedFrame>,
    calls: HashMap<u64, CancellationToken>,
    streams: HashMap<u64, Subscription>,
    tasks: JoinSet<Finished>,
}

impl Session {
    fn new(control: mpsc::Sender<EncodedFrame>, events: mpsc::Sender<EncodedFrame>) -> Self {
        Self {
            control,
            events,
            calls: HashMap::new(),
            streams: HashMap::new(),
            tasks: JoinSet::new(),
        }
    }

    async fn run(
        &mut self,
        core: &mut Core,
        paths: &RuntimePaths,
        lease: &StateLease<'_>,
        frames: &mut mpsc::Receiver<ClientFrame>,
        stop: &CancellationToken,
    ) -> Result<()> {
        self.control
            .send(EncodedFrame::encode(&ServerFrame::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                data_root: paths.root.clone(),
                pid: std::process::id(),
                phase: core.phase(),
            })?)
            .await?;
        loop {
            let frame = tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(()),
                _ = core.stopped() => anyhow::bail!("kernel stopped"),
                Some(result) = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    match result? {
                        Finished::Call(id) => { self.calls.remove(&id); }
                        Finished::Stream(id) => { self.streams.remove(&id); }
                    }
                    continue;
                }
                frame = frames.recv() => match frame {
                    Some(frame) => frame,
                    None => return Ok(()),
                },
            };
            self.handle(core, paths, lease, frame).await?;
        }
    }

    async fn handle(
        &mut self,
        core: &mut Core,
        paths: &RuntimePaths,
        lease: &StateLease<'_>,
        frame: ClientFrame,
    ) -> Result<()> {
        match frame {
            ClientFrame::Hello { .. } => anyhow::bail!("duplicate Hello"),
            ClientFrame::Request { id, body } => {
                ensure!(
                    id != 0 && !self.calls.contains_key(&id),
                    "duplicate or reserved request ID"
                );
                if let Core::Ready(app) = core {
                    self.call(app.clone(), id, body)?;
                } else {
                    let result = core.configure(paths, lease, body).await;
                    self.control.try_send(EncodedFrame::response(id, result))?;
                }
            }
            ClientFrame::Cancel { id } => {
                if let Some(token) = self.calls.get(&id) {
                    token.cancel();
                }
            }
            ClientFrame::Subscribe { stream_id, topic } => {
                ensure!(
                    !self.streams.contains_key(&stream_id),
                    "duplicate stream ID"
                );
                let Core::Ready(app) = core else {
                    let reason =
                        StreamEndReason::Error(RpcError::Unavailable("core is not ready".into()));
                    self.control
                        .try_send(EncodedFrame::stream_end(stream_id, reason))?;
                    return Ok(());
                };
                ensure!(self.streams.len() < MAX_ACTIVE, "too many subscriptions");
                let stream = Subscription::new();
                let pump = stream.run(app, stream_id, topic, self.events.clone());
                self.streams.insert(stream_id, stream);
                self.tasks.spawn(async move {
                    pump.await;
                    Finished::Stream(stream_id)
                });
            }
            ClientFrame::Unsubscribe { stream_id } => {
                if let Some(stream) = self.streams.get(&stream_id) {
                    stream.cancel();
                }
            }
            ClientFrame::StreamCredit { stream_id, permits } => {
                if let Some(stream) = self.streams.get(&stream_id) {
                    stream.grant(permits)?;
                }
            }
        }
        Ok(())
    }

    fn call(&mut self, app: Arc<Composition>, id: u64, body: Request) -> Result<()> {
        ensure!(self.calls.len() < MAX_ACTIVE, "too many requests");
        let cancel = CancellationToken::new();
        self.calls.insert(id, cancel.clone());
        let replies = self.control.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                result = dispatch::ready(&app, body) => {
                    let _ = replies.send(EncodedFrame::response(id, result)).await;
                }
            }
            Finished::Call(id)
        });
        Ok(())
    }
}
