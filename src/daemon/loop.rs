use crate::memory::paths::RuntimePaths;
use miumiu_contracts::daemon::{is_pid_alive, read_pid_file, try_remove_pid_file_if_matches};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

const SERVER_SHUTDOWN_TIMEOUT_SECS: u64 = 10;

pub async fn run_daemon_loop(
    paths: RuntimePaths,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let pid = std::process::id();
    let pid_path = Path::new(&paths.pid_file);
    match OpenOptions::new().write(true).create_new(true).open(pid_path) {
        Ok(mut file) => writeln!(file, "{pid}")?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if let Some(p) = read_pid_file(pid_path).filter(|p| is_pid_alive(*p)) {
                anyhow::bail!("daemon already running (pid {p})");
            }
            std::fs::write(pid_path, format!("{pid}\n"))?;
        }
        Err(e) => return Err(e.into()),
    }

    // Setup stays inside the daemon process even before credentials exist.
    let setup_listener = if let Err(reason) = super::setup::validate_runtime_configuration(&paths) {
        // Provider setup cannot repair a capability typo in an explicit profile.
        if matches!(reason.downcast_ref(), Some(plugin_config::ConfigError::UnknownFeature { .. })) {
            try_remove_pid_file_if_matches(pid_path, pid);
            return Err(reason);
        }
        tracing::warn!("configuration is not ready, serving setup until it is: {reason:#}");
        match super::setup::serve_until_configured(&paths, &mut shutdown).await? {
            Some(listener) => Some(listener),
            None => {
                try_remove_pid_file_if_matches(pid_path, pid);
                return Ok(());
            }
        }
    } else {
        None
    };
    let memory_operator_capability =
        super::protocol::load_or_create_capability(&paths.memory_operator_capability())?;
    let daemon_config = crate::runtime::config::load_daemon_config(&paths)?;
    let listener = match setup_listener {
        Some(listener) => listener,
        None => {
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, daemon_config.port))
                .await?
        }
    };

    let runtime = Arc::new(crate::runtime::chat_runtime::Runtime::start(&paths).await?);
    let auth_token = daemon_config.effective_auth_token();

    let (tx, rx) = watch::channel(false);
    let server = match super::server::ChatServer::start_with_listener(
        runtime.clone(),
        listener,
        auth_token,
        memory_operator_capability,
        rx,
    )
    .await
    {
        Ok(server) => server,
        Err(error) => {
            if let Err(cleanup) = runtime.shutdown(std::time::Duration::from_secs(10)).await {
                return Err(error.context(format!(
                    "runtime cleanup after server startup failure: {cleanup}"
                )));
            }
            return Err(error);
        }
    };

    tracing::info!("miumiu daemon started on port {}", server.port);

    let mut session_cleanup_interval = tokio::time::interval(std::time::Duration::from_secs(
        daemon_config.session_cleanup_interval_secs,
    ));
    session_cleanup_interval.tick().await;
    let session_idle_timeout =
        std::time::Duration::from_secs(daemon_config.session_idle_timeout_secs);

    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .map_err(|e| {
            tracing::warn!(
                "failed to install SIGHUP handler: {e} — config reload via signal unavailable"
            );
        })
        .ok();

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                tracing::info!("shutdown signal received");
                let _ = tx.send(true);
                break;
            }
            _ = async {
                if let Some(s) = sighup.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                tracing::info!("SIGHUP received — reloading configuration");
                match runtime.reload_config().await {
                    Ok(result) => tracing::info!("config reload: {result}"),
                    Err(e) => tracing::warn!("config reload failed: {e}"),
                }
            }
            _ = session_cleanup_interval.tick() => {
                let removed = runtime.cleanup_idle_sessions(session_idle_timeout).await;
                if removed > 0 {
                    tracing::info!("idle session cleanup removed {removed} session(s)");
                }
            }
        }
    }

    let server_result = server
        .wait_for_shutdown(std::time::Duration::from_secs(SERVER_SHUTDOWN_TIMEOUT_SECS))
        .await;
    if let Err(e) = &server_result {
        tracing::warn!("daemon server shutdown error: {e}");
    }
    let runtime_result = runtime.shutdown(std::time::Duration::from_secs(10)).await;
    if let Err(e) = &runtime_result {
        tracing::warn!("runtime shutdown error: {e}");
    }
    try_remove_pid_file_if_matches(pid_path, pid);
    match (server_result, runtime_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(server), Err(runtime)) => Err(anyhow::anyhow!("{server}; {runtime}")),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unknown_profile_features_fail_before_serving_setup() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let config = serde_json::json!({
            "llm": { "providers": {}, "routing": {} },
            "agents": { "defaultProfile": "reader", "profiles": {
                "reader": { "id": "reader", "revision": 1, "features": [{ "feature": "workspace/reed" }] }
            } }
        });
        std::fs::write(&paths.config, config.to_string()).unwrap();
        let (_stop, shutdown) = watch::channel(false);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_daemon_loop(paths.clone(), shutdown),
        ).await.expect("invalid grants must not wait for setup");
        let error = outcome.unwrap_err();
        assert!(error.to_string().contains("workspace/reed"), "{error}");
        assert!(!Path::new(&paths.pid_file).exists());
        assert!(!paths.memory_operator_capability().exists());
        assert!(!Path::new(&paths.runtime_store_dir).exists());
        assert!(!Path::new(&paths.memory_store_dir).exists());
    }
}
