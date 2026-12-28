use miumiu_client::{Client, Error as ClientError};
use plugin_config::RuntimePaths;
mod resolver;

/// Connection owner for standalone NSH runs (`nsh run`,
/// `nsh dev`, `nsh package`, and `miumiu-desktop`).
pub struct LocalDaemonHost {
    paths: RuntimePaths,
    client: tokio::sync::OnceCell<Client>,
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

    /// Constructs a host bound to explicit [`RuntimePaths`].
    pub fn with_paths(paths: RuntimePaths) -> Self {
        Self {
            paths,
            client: tokio::sync::OnceCell::new(),
        }
    }

    async fn connect(&self) -> miumiu_client::Result<Client> {
        // Attaching to a verified, already running service needs no binary.
        let missing = match resolver::resolve() {
            Ok(exe) => return Client::connect_or_start(&self.paths, &exe).await,
            Err(error) => error,
        };
        match Client::connect(&self.paths).await {
            Err(ClientError::Transport(e)) if e.is_connect() => Err(missing.into()),
            result => result,
        }
    }

    pub(crate) async fn client(&self) -> miumiu_client::Result<Client> {
        self.client
            .get_or_try_init(|| self.connect())
            .await
            .cloned()
    }
}
