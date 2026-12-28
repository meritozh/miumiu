use super::resolver;
use futures::future::BoxFuture;
use miumiu_client::rpc::{spawn_helper, Reply, Request, Response, RpcClient, EXIT_LEASE_BUSY};
use plugin_config::RuntimePaths;
use std::{fmt, future::Future, process::ExitStatus};
use tokio::{
    process::Child,
    time::{timeout, timeout_at, Duration, Instant},
};

const GRACE: Duration = Duration::from_secs(12);
pub(super) const TOTAL: Duration = Duration::from_secs(15);
const HELLO: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(super) enum Failure {
    Busy,
    Exit(String),
    Reap(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("Busy"),
            Self::Exit(s) | Self::Reap(s) => f.write_str(s),
        }
    }
}

pub(super) struct Starting {
    child: Option<Child>,
    hello: BoxFuture<'static, Reply<RpcClient>>,
}

impl Starting {
    pub fn spawn(paths: &RuntimePaths) -> Result<Self, Failure> {
        let exe = resolver::resolve().map_err(|e| Failure::Exit(e.to_string()))?;
        let core = spawn_helper(paths, &exe).map_err(|e| Failure::Exit(e.to_string()))?;
        Ok(Self {
            child: Some(core.child),
            hello: Box::pin(RpcClient::connect(core.stream, paths.root.clone())),
        })
    }

    pub fn transport<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
        stream: S,
        root: String,
    ) -> Self {
        Self {
            child: None,
            hello: Box::pin(RpcClient::connect(stream, root)),
        }
    }

    pub async fn connect(
        self,
        stop: impl Future<Output = ()>,
    ) -> Result<Option<(RpcClient, Option<Child>)>, Failure> {
        let Self { mut child, hello } = self;
        let result = tokio::select! {
            biased;
            _=stop=>None,
            status=exited(&mut child)=>return Err(early(status?, "before RPC handshake")),
            result=timeout(HELLO,hello)=>Some(result),
        };
        let reason = match result {
            Some(Ok(Ok(client))) => return Ok(Some((client, child))),
            Some(Ok(Err(e))) => Some(e.to_string()),
            Some(Err(_)) => Some("RPC handshake timed out".into()),
            None => None,
        };
        // Dropping the handshake closes the socket. EOF may precede wait(2)
        // by a scheduling turn, so classify Busy only from the reaped status.
        let status = reap(child, Instant::now()).await?;
        match (reason, status) {
            (None, _) => Ok(None),
            (Some(reason), Some(status)) => Err(early(status, &reason)),
            (Some(reason), None) => Err(Failure::Exit(reason)),
        }
    }
}

fn early(status: ExitStatus, reason: &str) -> Failure {
    if status.code() == Some(EXIT_LEASE_BUSY) {
        Failure::Busy
    } else {
        Failure::Exit(format!("{status} ({reason})"))
    }
}

async fn exited(child: &mut Option<Child>) -> Result<ExitStatus, Failure> {
    match child {
        Some(child) => child.wait().await.map_err(|e| Failure::Reap(e.to_string())),
        None => std::future::pending().await,
    }
}

pub(super) async fn monitor(
    client: RpcClient,
    mut child: Option<Child>,
    stop: impl Future<Output = ()>,
) -> Result<(), Failure> {
    tokio::select! {
        biased;
        _=stop=>{},
        status=exited(&mut child)=>{
            client.close();
            return Err(Failure::Exit(status?.to_string()))
        }
        _=client.closed()=>{
            let status=reap(child,Instant::now()).await?;
            return Err(Failure::Exit(status.map(|s|s.to_string()).unwrap_or_else(||"core disconnected".into())))
        }
    }
    let start = Instant::now();
    let reply = timeout_at(start + GRACE, client.request(Request::Shutdown)).await;
    client.close();
    if !matches!(reply, Ok(Ok(Response::Unit))) {
        tracing::warn!("core stopped without acknowledging Shutdown");
    }
    reap(child, start).await.map(|_| ())
}

pub(super) async fn reap(
    child: Option<Child>,
    start: Instant,
) -> Result<Option<ExitStatus>, Failure> {
    let Some(mut child) = child else {
        return Ok(None);
    };
    let result = match timeout_at(start + GRACE, child.wait()).await {
        Ok(result) => result,
        Err(_) => {
            child
                .start_kill()
                .map_err(|e| Failure::Reap(e.to_string()))?;
            timeout_at(start + TOTAL, child.wait())
                .await
                .map_err(|_| Failure::Reap("core did not exit after SIGKILL".into()))?
        }
    };
    result.map(Some).map_err(|e| Failure::Reap(e.to_string()))
}

#[test]
fn lease_code_is_only_special_before_hello() {
    use std::os::unix::process::ExitStatusExt;
    assert!(matches!(
        early(ExitStatus::from_raw(EXIT_LEASE_BUSY << 8), "EOF"),
        Failure::Busy
    ));
    assert!(matches!(
        early(ExitStatus::from_raw(1 << 8), "EOF"),
        Failure::Exit(_)
    ));
}
