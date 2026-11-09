use crate::memory::paths::RuntimePaths;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use tokio::sync::watch;

const SERVER_SHUTDOWN_TIMEOUT_SECS: u64 = 10;

pub async fn run_daemon_loop(
    paths: RuntimePaths,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let pid = std::process::id();
    // Atomic check-and-claim: refuse to start if the PID file already exists
    // and points to a live process. If it points to a dead one, take it over.
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&paths.pid_file)
    {
        Ok(mut file) => {
            writeln!(file, "{pid}")?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = std::fs::read_to_string(&paths.pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok());
            if let Some(p) = existing {
                if super::service::is_pid_alive(p) {
                    anyhow::bail!("daemon already running (pid {p})");
                }
            }
            // Stale PID file — overwrite.
            std::fs::write(&paths.pid_file, format!("{pid}\n"))?;
        }
        Err(e) => return Err(e.into()),
    }

    // Setup stays inside the daemon process even before credentials exist.
    let setup_listener = if !crate::daemon::setup::runtime_configuration_ready(&paths) {
        match crate::daemon::setup::serve_until_configured(&paths, &mut shutdown).await? {
            Some(listener) => Some(listener),
            None => {
                let _ = std::fs::remove_file(&paths.pid_file);
                return Ok(());
            }
        }
    } else {
        None
    };
    let daemon_config = crate::runtime::config::load_daemon_config(&paths)?;
    let listener = match setup_listener {
        Some(listener) => listener,
        None => {
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, daemon_config.port))
                .await?
        }
    };

    let memory_operator_capability =
        crate::daemon::memory_wire::load_or_create_capability(&paths.memory_operator_capability())?;

    let runtime = Arc::new(
        crate::runtime::chat_runtime::Runtime::start::<crate::composition::DefaultBundle>(&paths)
            .await?,
    );
    let workflow_runner = runtime.workflow_runner_if_available().cloned();
    let workflow_interval_secs = 60;

    // Set up event bus for Rhai workflow event sources.
    // Scripts with `// @schedule N` in their header get a timer source.
    let mut event_bus = crate::workflow::event_sources::EventBus::new();
    let scheduled = workflow_runner
        .as_ref()
        .map(|runner| {
            crate::workflow::event_sources::auto_discover_timers(
                runner.rhai_scripts(),
                &mut event_bus,
            )
        })
        .unwrap_or_default();
    if !scheduled.is_empty() {
        for (name, interval) in &scheduled {
            tracing::info!(
                "scheduled Rhai workflow '{name}' every {interval}s via @schedule annotation"
            );
        }
    }
    // Auth token: prefer explicit config, fall back to MIUMIU_DAEMON_TOKEN
    // env var so secrets don't have to live in the config file.
    let auth_token =
        daemon_config
            .auth_token
            .clone()
            .or_else(|| match std::env::var("MIUMIU_DAEMON_TOKEN") {
                Ok(val) if !val.is_empty() => {
                    tracing::info!(
                        "auth token loaded from MIUMIU_DAEMON_TOKEN environment variable"
                    );
                    Some(val)
                }
                _ => None,
            });

    let (tx, rx) = watch::channel(false);
    let server = match crate::daemon::server::ChatServer::start_with_listener(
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

    if let Some(runner) = workflow_runner.clone() {
        event_bus.start(runner);
    }

    tracing::info!("miumiu daemon started on port {}", server.port);

    let mut workflow_interval =
        tokio::time::interval(std::time::Duration::from_secs(workflow_interval_secs));
    workflow_interval.tick().await; // skip first immediate tick
    let mut session_cleanup_interval = tokio::time::interval(std::time::Duration::from_secs(
        daemon_config.session_cleanup_interval_secs,
    ));
    session_cleanup_interval.tick().await; // skip first immediate tick
    let session_idle_timeout =
        std::time::Duration::from_secs(daemon_config.session_idle_timeout_secs);

    // Optional SIGHUP handler for config reload. If registration fails (e.g.
    // in environments without signal support), we log and continue without
    // this capability rather than aborting startup.
    let mut sighup: Option<tokio::signal::unix::Signal> =
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(
                    "failed to install SIGHUP handler: {e} — config reload via signal unavailable"
                );
                None
            }
        };

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                tracing::info!("shutdown signal received");
                let _ = tx.send(true);
                break;
            }
            _ = async {
                match sighup.as_mut() {
                    Some(s) => {
                        s.recv().await;
                    }
                    None => {
                        std::future::pending::<()>().await;
                    }
                }
            } => {
                tracing::info!("SIGHUP received — reloading configuration");
                match runtime.reload_config().await {
                    Ok(result) => tracing::info!("config reload: {result}"),
                    Err(e) => tracing::warn!("config reload failed: {e}"),
                }
            }
            _ = workflow_interval.tick() => {
                if let Some(runner) = &workflow_runner {
                    for result in runner.run_due().await {
                        match result {
                            Ok(run) => tracing::info!(
                                "workflow {} run {} completed",
                                run.workflow_id,
                                run.run_id
                            ),
                            Err(error) => tracing::warn!("workflow run failed: {error}"),
                        }
                    }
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

    // Stop accepting requests and let in-flight HTTP work drain while the
    // runtime it depends on is still available.
    let server_result = server
        .wait_for_shutdown(std::time::Duration::from_secs(SERVER_SHUTDOWN_TIMEOUT_SECS))
        .await;
    if let Err(e) = &server_result {
        tracing::warn!("daemon server shutdown error: {e}");
    }

    // Cleanup still runs after a server failure, but a timed-out or failed
    // work shutdown must reach the foreground process exit status.
    event_bus.shutdown().await;
    let runtime_result = runtime.shutdown(std::time::Duration::from_secs(10)).await;
    if let Err(e) = &runtime_result {
        tracing::warn!("runtime shutdown error: {e}");
    }

    // Only remove the PID file if it still names this process. Avoids racing
    // with a fresh daemon that may have replaced it after a stale-PID takeover.
    if let Ok(contents) = std::fs::read_to_string(&paths.pid_file) {
        if contents.trim().parse::<u32>().ok() == Some(pid) {
            let _ = std::fs::remove_file(&paths.pid_file);
        }
    }
    match (server_result, runtime_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(server), Err(runtime)) => Err(anyhow::anyhow!("{server}; {runtime}")),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}
