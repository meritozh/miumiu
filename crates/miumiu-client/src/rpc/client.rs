use super::{
    read_frame, write_frame, ClientFrame, CorePhase, EncodedFrame, Request, Response, RpcError,
    ServerFrame, StreamEndReason, StreamEvent, StreamTopic, PROTOCOL_VERSION,
};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot, watch},
};

type Reply = Result<Response, RpcError>;
type Delivery = Result<StreamEvent, StreamEndReason>;

#[derive(Default)]
struct Pending {
    next: u64,
    requests: HashMap<u64, oneshot::Sender<Reply>>,
    streams: HashMap<u64, mpsc::Sender<Delivery>>,
}

impl Pending {
    // Late responses after a local cancellation are harmless. Never await a
    // subscriber here: one item and the terminal reason each have a slot.
    fn deliver(&mut self, frame: ServerFrame) -> Result<(), RpcError> {
        match frame {
            ServerFrame::HelloAck { .. } => {
                return Err(RpcError::InvalidInput("duplicate HelloAck".into()))
            }
            ServerFrame::Response { id, result } => {
                if let Some(reply) = self.requests.remove(&id) {
                    let _ = reply.send(result);
                }
            }
            ServerFrame::StreamItem { stream_id, item } => {
                if let Some(stream) = self.streams.get(&stream_id) {
                    stream
                        .try_send(Ok(item))
                        .map_err(|_| RpcError::InvalidInput("stream exceeded credit".into()))?;
                }
            }
            ServerFrame::StreamEnd { stream_id, reason } => {
                if let Some(stream) = self.streams.remove(&stream_id) {
                    let _ = stream.try_send(Err(reason));
                }
            }
        }
        Ok(())
    }
}

fn disconnected() -> RpcError {
    RpcError::Unavailable("core disconnected".into())
}

fn transport(error: io::Error) -> RpcError {
    RpcError::Unavailable(error.to_string())
}

#[derive(Clone)]
pub struct RpcClient {
    pid: u32,
    phase: CorePhase,
    pending: Arc<Mutex<Pending>>,
    control: mpsc::Sender<EncodedFrame>,
    subscriptions: mpsc::Sender<EncodedFrame>,
    close: watch::Sender<()>,
}

impl RpcClient {
    pub async fn connect<S>(mut stream: S, data_root: impl Into<String>) -> Result<Self, RpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let data_root = data_root.into();
        let hello = ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            data_root: data_root.clone(),
        };
        write_frame(&mut stream, &hello).await.map_err(transport)?;
        let (pid, phase) = match read_frame(&mut stream).await.map_err(transport)? {
            ServerFrame::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                data_root: root,
                pid,
                phase,
            } if root == data_root => (pid, phase),
            ServerFrame::Response {
                id: 0,
                result: Err(error),
            } => return Err(error),
            _ => {
                return Err(RpcError::InvalidInput(
                    "RPC version or data root mismatch".into(),
                ))
            }
        };

        let pending = Arc::new(Mutex::new(Pending::default()));
        // A long-lived watch reserves an unsubscribe slot. Isolate those
        // reservations and all credit traffic from control admission.
        let (control, mut calls) = mpsc::channel::<EncodedFrame>(128);
        let (subscriptions, mut watches) = mpsc::channel::<EncodedFrame>(128);
        let (close, mut closing) = watch::channel(());
        let active = pending.clone();
        tokio::spawn(async move {
            let (mut reader, mut writer) = tokio::io::split(stream);
            let read = async {
                loop {
                    let frame = match read_frame(&mut reader).await {
                        Ok(frame) => frame,
                        Err(error) => break transport(error),
                    };
                    if let Err(error) = active.lock().unwrap().deliver(frame) {
                        break error;
                    }
                }
            };
            let write = async {
                loop {
                    let frame = tokio::select! {
                        biased;
                        frame = calls.recv() => frame,
                        frame = watches.recv() => frame,
                    };
                    let Some(frame) = frame else {
                        break disconnected();
                    };
                    if let Err(error) = frame.write(&mut writer).await {
                        break transport(error);
                    }
                }
            };
            // Either half failing retires the entire connection, including
            // queued writes. No pending operation crosses a helper generation.
            let error = tokio::select! {
                _ = closing.changed() => disconnected(),
                error = read => error,
                error = write => error,
            };
            drop(calls);
            drop(watches);
            let mut active = active.lock().unwrap();
            for (_, reply) in active.requests.drain() {
                let _ = reply.send(Err(error.clone()));
            }
            active.streams.clear();
        });
        Ok(Self {
            pid,
            phase,
            pending,
            control,
            subscriptions,
            close,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The handshake phase. Successful setup/reset replies describe transitions.
    pub fn initial_phase(&self) -> &CorePhase {
        &self.phase
    }

    pub fn close(&self) {
        self.close.send_replace(());
    }

    pub async fn closed(&self) {
        self.control.closed().await;
    }

    pub async fn request(&self, body: Request) -> Reply {
        let (tx, rx) = oneshot::channel();
        let _call = self.register(
            &self.control,
            |id| ClientFrame::Request { id, body },
            |pending, id| {
                pending.requests.insert(id, tx);
            },
        )?;
        rx.await.unwrap_or_else(|_| Err(disconnected()))
    }

    /// The server waits for demand from recv before reading the next page.
    pub fn subscribe(&self, topic: StreamTopic) -> Result<RpcStream, RpcError> {
        let (tx, rx) = mpsc::channel(2);
        let registration = self.register(
            &self.subscriptions,
            |stream_id| ClientFrame::Subscribe { stream_id, topic },
            |pending, stream_id| {
                pending.streams.insert(stream_id, tx);
            },
        )?;
        Ok(RpcStream {
            registration,
            writer: self.subscriptions.clone(),
            rx,
            state: Demand::Idle,
        })
    }

    // Reserve the cancellation slot before publishing an ID. Even during a
    // burst Drop can cancel synchronously, without a detached task or retry.
    fn register(
        &self,
        writer: &mpsc::Sender<EncodedFrame>,
        start: impl FnOnce(u64) -> ClientFrame,
        track: impl FnOnce(&mut Pending, u64),
    ) -> Result<Registration, RpcError> {
        let busy = || {
            if writer.is_closed() {
                disconnected()
            } else {
                RpcError::Unavailable("RPC queue full".into())
            }
        };
        let cancel = writer.clone().try_reserve_owned().map_err(|_| busy())?;
        let slot = writer.try_reserve().map_err(|_| busy())?;
        let id = {
            let mut pending = self.pending.lock().unwrap();
            pending.next += 1;
            pending.next
        };
        let frame =
            EncodedFrame::encode(&start(id)).map_err(|e| RpcError::InvalidInput(e.to_string()))?;
        let mut pending = self.pending.lock().unwrap();
        if writer.is_closed() {
            return Err(disconnected());
        }
        track(&mut pending, id);
        slot.send(frame);
        Ok(Registration {
            id,
            pending: self.pending.clone(),
            cancel: Some(cancel),
        })
    }
}

struct Registration {
    id: u64,
    pending: Arc<Mutex<Pending>>,
    cancel: Option<mpsc::OwnedPermit<EncodedFrame>>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap();
        let id = self.id;
        let frame = if pending.requests.remove(&id).is_some() {
            ClientFrame::Cancel { id }
        } else if pending.streams.remove(&id).is_some() {
            ClientFrame::Unsubscribe { stream_id: id }
        } else {
            return;
        };
        self.cancel
            .take()
            .unwrap()
            .send(EncodedFrame::encode(&frame).expect("fixed cancellation fits one frame"));
    }
}

pub struct RpcStream {
    registration: Registration,
    writer: mpsc::Sender<EncodedFrame>,
    rx: mpsc::Receiver<Delivery>,
    state: Demand,
}

enum Demand {
    Idle,
    Requested,
    Ended,
}

impl RpcStream {
    /// Cancelling this future does not issue a second credit on the next poll.
    /// Drop the stream to unsubscribe.
    pub async fn recv(&mut self) -> Result<Option<StreamEvent>, RpcError> {
        if matches!(self.state, Demand::Ended) {
            return Ok(None);
        }
        if matches!(self.state, Demand::Idle) && !self.rx.is_closed() {
            let credit = ClientFrame::StreamCredit {
                stream_id: self.registration.id,
                permits: 1,
            };
            self.writer
                .send(EncodedFrame::encode(&credit).expect("fixed credit fits one frame"))
                .await
                .map_err(|_| disconnected())?;
            self.state = Demand::Requested;
        }
        let delivery = self.rx.recv().await;
        self.state = Demand::Ended;
        match delivery {
            Some(Ok(item)) => {
                self.state = Demand::Idle;
                Ok(Some(item))
            }
            Some(Err(StreamEndReason::Error(error))) => Err(error),
            Some(Err(_)) => Ok(None),
            None => Err(disconnected()),
        }
    }
}
