use crate::{Failure, Health, API_VERSION, API_VERSION_HEADER};
use miumiu_contracts::daemon::{
    is_pid_alive, read_capability, read_pid_file, spawn_daemon_process,
    verify_daemon_identity_proof, SpawnedDaemonChild, DAEMON_HEALTH_NONCE_HEADER,
    DAEMON_IDENTITY_PROOF_HEADER, DAEMON_MAX_HEALTH_BODY_BYTES, MEMORY_OPERATOR_CAPABILITY_HEADER,
};
use plugin_config::RuntimePaths;
use reqwest::{Method, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::time::{sleep, Instant};
use uuid::Uuid;

const MAX_CONTROL: usize = 16 * 1024 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("daemon transport: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("daemon returned HTTP {status}: {message}")]
    Http {
        status: u16,
        message: String,
        revision: Option<u64>,
    },
    #[error("invalid daemon response: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("daemon API version mismatch (expected {API_VERSION})")]
    Version,
    #[error("unverified daemon identity or data root")]
    Identity,
    #[error("invalid daemon protocol: {0}")]
    Protocol(&'static str),
    #[error(transparent)]
    Local(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn transient(&self) -> bool {
        match self {
            Self::Transport(error) => !error.is_builder(),
            Self::Http { status, .. } => matches!(status, 502..=504),
            _ => false,
        }
    }
}

struct Endpoint {
    url: String,
    root: String,
    token: Option<String>,
    capability: String,
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    endpoint: Arc<Endpoint>,
}

impl Client {
    pub async fn connect(paths: &RuntimePaths) -> Result<Self> {
        Self::open_connection(paths, None).await
    }

    /// The CLI supplies current_exe and the native host its discovered binary.
    /// A setup-only daemon is a valid connection for onboarding.
    pub async fn connect_or_start(paths: &RuntimePaths, executable: &Path) -> Result<Self> {
        Self::open_connection(paths, Some(executable)).await
    }

    async fn open_connection(paths: &RuntimePaths, executable: Option<&Path>) -> Result<Self> {
        let config = plugin_config::load_daemon_config(paths).map_err(anyhow::Error::from)?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .read_timeout(Duration::from_secs(45))
            .build()?;
        let url = format!("http://127.0.0.1:{}", config.port);
        let token = config.effective_auth_token();
        let connect = || Self::handshake(&http, &url, paths, token.as_deref());
        let Some(executable) = executable else {
            return connect().await;
        };

        let mut child = None;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let error = match tokio::time::timeout_at(deadline, connect()).await {
                Ok(Err(error)) if error.transient() => error,
                Ok(result) => return result,
                Err(_) => {
                    return Err(anyhow::anyhow!(
                        "daemon startup timed out, see {}",
                        paths.daemon_log
                    )
                    .into())
                }
            };
            let running = read_pid_file(Path::new(&paths.pid_file)).is_some_and(is_pid_alive);
            if !running
                && child.is_none()
                && matches!(error, Error::Transport(ref e) if e.is_connect())
            {
                paths.bootstrap_directories().map_err(anyhow::Error::from)?;
                child = Some(SpawnedDaemonChild::new(spawn_daemon_process(
                    executable,
                    &paths.root,
                    &paths.daemon_log,
                )?));
            }
            if let Some(started) = child.as_mut() {
                let exit = started.try_wait().map_err(anyhow::Error::from)?;
                if let Some(exit) = exit.filter(|_| !running) {
                    return Err(anyhow::anyhow!(
                        "daemon exited before startup ({exit}), see {}",
                        paths.daemon_log
                    )
                    .into());
                }
            }
            if Instant::now() >= deadline {
                return Err(error);
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    async fn handshake(
        http: &reqwest::Client,
        url: &str,
        paths: &RuntimePaths,
        token: Option<&str>,
    ) -> Result<Self> {
        let (capability, health) = Self::probe(http, url, paths).await?;
        let client = Self {
            http: http.clone(),
            endpoint: Arc::new(Endpoint {
                url: url.into(),
                root: paths.root.clone(),
                token: token.map(str::to_owned),
                capability,
            }),
        };
        if health.status == "setup" {
            client.setup_status().await?;
        } else {
            client.bootstrap().await?;
        }
        Ok(client)
    }

    async fn probe(
        http: &reqwest::Client,
        url: &str,
        paths: &RuntimePaths,
    ) -> Result<(String, Health)> {
        let nonce = Uuid::new_v4().simple().to_string();
        let response = http
            .get(format!("{url}/health"))
            .header(DAEMON_HEALTH_NONCE_HEADER, &nonce)
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        let response = successful(response).await?;
        let proof = response
            .headers()
            .get(DAEMON_IDENTITY_PROOF_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = bounded(response, DAEMON_MAX_HEALTH_BODY_BYTES).await?;
        let health: Health = serde_json::from_slice(&bytes).map_err(|_| Error::Version)?;
        if health.api_version != API_VERSION {
            return Err(Error::Version);
        }
        let capability = read_capability(&paths.memory_operator_capability())?;
        if !verify_daemon_identity_proof(&capability, API_VERSION, &paths.root, &nonce, &proof) {
            return Err(Error::Identity);
        }
        if !matches!(health.status.as_str(), "ok" | "setup") {
            return Err(Error::Protocol("unexpected health status"));
        }
        Ok((capability, health))
    }

    pub async fn health(&self) -> Result<Health> {
        let paths = RuntimePaths::resolve(&self.endpoint.root);
        let (capability, health) = Self::probe(&self.http, &self.endpoint.url, &paths).await?;
        if capability != self.endpoint.capability {
            return Err(Error::Identity);
        }
        Ok(health)
    }

    pub(crate) fn check_root(&self, version: u32, root: &str) -> Result<()> {
        if version != API_VERSION {
            return Err(Error::Version);
        }
        if root != self.endpoint.root {
            return Err(Error::Identity);
        }
        Ok(())
    }

    pub(crate) fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let request = self
            .http
            .request(method, format!("{}{path}", self.endpoint.url))
            .header(API_VERSION_HEADER, API_VERSION)
            .header(MEMORY_OPERATOR_CAPABILITY_HEADER, &self.endpoint.capability);
        match &self.endpoint.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }
}

pub(crate) async fn command<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    let response = successful(request.timeout(START_TIMEOUT).send().await?).await?;
    Ok(serde_json::from_slice(
        &bounded(response, MAX_CONTROL).await?,
    )?)
}

pub(crate) async fn successful(response: Response) -> Result<Response> {
    let status = response.status().as_u16();
    if response.status().is_success() {
        return Ok(response);
    }
    if status == 426 {
        return Err(Error::Version);
    }
    let bytes = bounded(response, 64 * 1024).await?;
    let failure = serde_json::from_slice::<Failure>(&bytes).unwrap_or(Failure {
        error: "request rejected".into(),
        revision: None,
    });
    Err(Error::Http {
        status,
        message: failure.error,
        revision: failure.revision,
    })
}

pub(crate) async fn bounded(mut response: Response, max: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > max - bytes.len() {
            return Err(Error::Protocol("response exceeds byte limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
