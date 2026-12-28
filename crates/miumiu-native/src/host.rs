//! One serialized state transition per event. The generation task, never a
//! caller awaiting a promise, owns the child from spawn through wait.
mod process;
mod resolver;
#[cfg(test)]
mod tests;

use miumiu_client::rpc::{CorePhase, Reply, Request, Response, RpcClient, RpcError};
use plugin_config::RuntimePaths;
use process::{Failure, Starting};
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::{timeout, Duration, Instant};

type Launch = Arc<dyn Fn() -> Result<Starting, Failure> + Send + Sync>;

pub struct LocalDaemonHost {
    state: watch::Sender<State>,
    launch: Launch,
    log: String,
}

enum Stage {
    Idle,
    Spawning,
    Running(RpcClient, CorePhase),
    Draining { restart: bool },
    Failed(Failure),
}

struct State {
    generation: u64,
    stage: Stage,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum FailureKind {
    Busy,
    Exit,
    Reap,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    phase: &'static str,
    failure_kind: Option<FailureKind>,
    generation: u64,
    reason: Option<String>,
    log_path: Option<String>,
}

impl State {
    fn status(&self, log: &str) -> Status {
        let (phase, reason) = match &self.stage {
            Stage::Idle => ("idle", None),
            Stage::Spawning => ("spawning", None),
            Stage::Draining { .. } => ("draining", None),
            Stage::Running(_, CorePhase::Ready) => ("ready", None),
            Stage::Running(_, CorePhase::Setup { reason }) => ("setup", Some(reason.clone())),
            Stage::Running(_, CorePhase::Recovery { reason }) => ("recovery", Some(reason.clone())),
            Stage::Failed(failure) => ("failed", Some(failure.to_string())),
        };
        let failure_kind = if let Stage::Failed(failure) = &self.stage {
            Some(match failure {
                Failure::Busy => FailureKind::Busy,
                Failure::Exit(_) => FailureKind::Exit,
                Failure::Reap(_) => FailureKind::Reap,
            })
        } else {
            None
        };
        Status {
            phase,
            generation: self.generation,
            reason,
            log_path: failure_kind.is_some().then(|| log.to_owned()),
            failure_kind,
        }
    }

    fn start(&mut self) {
        self.generation += 1;
        self.stage = Stage::Spawning;
    }
}

pub(crate) struct Connection {
    pub client: RpcClient,
    generation: u64,
    state: watch::Sender<State>,
}

impl Connection {
    pub fn current(&self) -> bool {
        let s = self.state.borrow();
        s.generation == self.generation && matches!(s.stage, Stage::Running(..))
    }

    pub fn configured(&self, next: CorePhase) {
        self.state.send_if_modified(|s| {
            if s.generation != self.generation {
                return false;
            }
            let Stage::Running(_, phase) = &mut s.stage else {
                return false;
            };
            if !matches!(
                (&*phase, &next),
                (CorePhase::Recovery { .. }, CorePhase::Setup { .. })
                    | (CorePhase::Setup { .. }, CorePhase::Ready)
            ) {
                return false;
            }
            *phase = next;
            true
        });
    }
}

impl LocalDaemonHost {
    /// Constructs a host using `MIUMIU_DESKTOP_DATA_ROOT`, then
    /// `MIUMIU_DAEMON_DATA_ROOT`, or [`RuntimePaths::default_root`].
    pub fn from_env() -> Self {
        let root = std::env::var("MIUMIU_DESKTOP_DATA_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("MIUMIU_DAEMON_DATA_ROOT")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .unwrap_or_else(RuntimePaths::default_root);
        Self::with_paths(RuntimePaths::resolve(&root))
    }

    pub fn with_paths(paths: RuntimePaths) -> Self {
        let log = paths.daemon_log.clone();
        Self::new(log, Arc::new(move || Starting::spawn(&paths)))
    }

    /// Construct an isolated host with a fresh stream per generation.
    pub fn with_transport<S>(
        paths: RuntimePaths,
        open: impl Fn() -> S + Send + Sync + 'static,
    ) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        Self::new(
            paths.daemon_log,
            Arc::new(move || Ok(Starting::transport(open(), paths.root.clone()))),
        )
    }

    fn new(log: String, launch: Launch) -> Self {
        let (state, _) = watch::channel(State {
            generation: 0,
            stage: Stage::Idle,
        });
        Self { state, launch, log }
    }

    // send_if_modified is the single serialization point. No lock spans I/O.
    fn begin(&self, restart: bool) -> Reply<u64> {
        let mut target = Err(stopping());
        self.state.send_if_modified(|s| {
            match &s.stage {
                Stage::Idle | Stage::Failed(_) if s.generation == 0 || restart => {
                    s.start();
                    target = Ok(s.generation);
                    crate::tokio_rt().spawn(drive(
                        self.state.clone(),
                        self.launch.clone(),
                        restart,
                    ));
                    return true;
                }
                Stage::Running(..) if restart => {
                    target = Ok(s.generation + 1);
                    s.stage = Stage::Draining { restart: true };
                    return true;
                }
                Stage::Running(..) | Stage::Spawning => target = Ok(s.generation),
                Stage::Draining { restart: true } if restart => target = Ok(s.generation + 1),
                Stage::Failed(e) => target = Err(RpcError::Unavailable(e.to_string())),
                _ => {}
            }
            false
        });
        target
    }

    // Pin the target before handing a JS call to the I/O executor. Even a
    // delayed task cannot submit an old write to the next generation.
    pub(crate) fn connection(
        &self,
    ) -> impl std::future::Future<Output = Reply<Connection>> + Send + 'static {
        let generation = self.begin(false);
        let state = self.state.clone();
        async move { Self::wait(state, generation?).await }
    }

    async fn wait(state: watch::Sender<State>, generation: u64) -> Reply<Connection> {
        let mut rx = state.subscribe();
        let s = rx
            .wait_for(|s| match s.stage {
                Stage::Draining { restart: true } if s.generation + 1 == generation => false,
                Stage::Spawning if s.generation == generation => false,
                _ => true,
            })
            .await
            .map_err(|_| stopping())?;
        match &s.stage {
            Stage::Running(client, _) if s.generation == generation => Ok(Connection {
                generation,
                client: client.clone(),
                state,
            }),
            Stage::Failed(e) => Err(RpcError::Unavailable(e.to_string())),
            _ => Err(stopping()),
        }
    }

    pub(crate) fn status(&self) -> Status {
        self.state.borrow().status(&self.log)
    }

    pub(crate) fn statuses(&self) -> impl futures::Stream<Item = Status> + '_ {
        let rx = self.state.subscribe();
        futures::stream::unfold((rx, true), move |(mut rx, initial)| async move {
            if !initial && rx.changed().await.is_err() {
                return None;
            }
            let status = rx.borrow_and_update().status(&self.log);
            Some((status, (rx, false)))
        })
    }

    pub(crate) async fn start(&self, restart: bool) -> Reply<Status> {
        let result = match self.begin(restart) {
            Ok(g) => Self::wait(self.state.clone(), g).await,
            Err(e) => Err(e),
        };
        let state = self.state.borrow();
        if !matches!(state.stage, Stage::Failed(_)) {
            result?;
        }
        Ok(state.status(&self.log))
    }

    pub(crate) async fn reset(&self) -> Reply<Status> {
        let connection = self.connection().await?;
        let Response::Phase(next @ CorePhase::Setup { .. }) = connection
            .client
            .request(Request::ResetState { confirm: true })
            .await?
        else {
            return Err(RpcError::Internal("unexpected reset response".into()));
        };
        connection.configured(next);
        if !connection.current() {
            return Err(stopping());
        }
        Ok(self.status())
    }

    fn stop(&self) {
        self.state.send_if_modified(|s| {
            match s.stage {
                Stage::Idle | Stage::Failed(_) => {
                    s.generation = s.generation.max(1);
                    s.stage = Stage::Idle;
                }
                Stage::Draining { restart: false } => return false,
                _ => s.stage = Stage::Draining { restart: false },
            }
            true
        });
    }

    pub(crate) async fn shutdown(&self) -> Reply<()> {
        self.stop();
        let mut rx = self.state.subscribe();
        let state = timeout(
            process::TOTAL,
            rx.wait_for(|s| !matches!(s.stage, Stage::Draining { .. })),
        )
        .await
        .map_err(|_| RpcError::Unavailable("core shutdown timed out".into()))?
        .map_err(|_| stopping())?;
        match &state.stage {
            Stage::Idle => Ok(()),
            Stage::Failed(e) => Err(RpcError::Unavailable(e.to_string())),
            _ => Err(stopping()),
        }
    }
}

impl Drop for LocalDaemonHost {
    fn drop(&mut self) {
        self.stop()
    }
}

pub(crate) fn stopping() -> RpcError {
    RpcError::Unavailable("core generation retired".into())
}

async fn drive(state: watch::Sender<State>, launch: Launch, mut handoff: bool) {
    loop {
        let result = generation(&state, &launch, handoff).await;
        let mut restart = false;
        state.send_modify(|s| match (result, &s.stage) {
            (Err(Failure::Reap(reason)), _) => s.stage = Stage::Failed(Failure::Reap(reason)),
            (_, Stage::Draining { restart: true }) => {
                s.start();
                restart = true;
            }
            (_, Stage::Draining { restart: false }) => s.stage = Stage::Idle,
            (Err(e), _) => s.stage = Stage::Failed(e),
            _ => s.stage = Stage::Idle,
        });
        if !restart {
            return;
        }
        handoff = true;
    }
}

async fn generation(
    state: &watch::Sender<State>,
    launch: &Launch,
    handoff: bool,
) -> Result<(), Failure> {
    let mut rx = state.subscribe();
    let until = Instant::now() + Duration::from_secs(2);
    let mut retry = handoff;
    let (client, child) = loop {
        if !matches!(rx.borrow().stage, Stage::Spawning) {
            return Ok(());
        }
        let start = match launch() {
            Ok(start) => start.connect(stopping_generation(&mut rx)).await,
            Err(e) => Err(e),
        };
        match start {
            Ok(Some(connected)) => break connected,
            Ok(None) => return Ok(()),
            Err(Failure::Busy) if retry && Instant::now() < until => {
                retry = false;
                tokio::select! {
                    _=stopping_generation(&mut rx)=>return Ok(()),
                    _=tokio::time::sleep(Duration::from_millis(200))=>{}
                }
            }
            Err(e) => return Err(e),
        }
    };
    let running = state.send_if_modified(|s| {
        if !matches!(s.stage, Stage::Spawning) {
            return false;
        }
        s.stage = Stage::Running(client.clone(), client.initial_phase().clone());
        true
    });
    if !running {
        client.close();
        return process::reap(child, Instant::now()).await.map(|_| ());
    }
    process::monitor(client, child, stopping_generation(&mut rx)).await
}

async fn stopping_generation(rx: &mut watch::Receiver<State>) {
    let _ = rx
        .wait_for(|s| matches!(s.stage, Stage::Draining { .. }))
        .await;
}
