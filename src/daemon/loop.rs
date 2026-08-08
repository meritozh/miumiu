use crate::memory::paths::RuntimePaths;
use crate::runtime::config::load_config;
use mmdb::{AuditContext, MaintenanceTrigger};
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use tokio::sync::watch;

const DREAM_CYCLE_INTERVAL_SECS: u64 = 1800; // 30 minutes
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
                if pid_is_alive(p) {
                    anyhow::bail!("daemon already running (pid {p})");
                }
            }
            // Stale PID file — overwrite.
            std::fs::write(&paths.pid_file, format!("{pid}\n"))?;
        }
        Err(e) => return Err(e.into()),
    }

    // Read config for daemon settings (port, auth token).
    let daemon_config = match load_config(&paths)? {
        crate::runtime::config::LoadConfigResult::Ok(cfg) => cfg.daemon.clone(),
        crate::runtime::config::LoadConfigResult::StubWritten { .. } => {
            anyhow::bail!("config stub written — please edit config.json with your API keys");
        }
    };

    let runtime = Arc::new(crate::runtime::chat_runtime::ChatRuntime::start(&paths).await?);
    let store = runtime.store.clone();
    let workflow_runner = runtime.workflow_runner.clone();
    let workflow_interval_secs = 60;

    // Set up event bus for Rhai workflow event sources.
    // Scripts with `// @schedule N` in their header get a timer source.
    let mut event_bus = crate::workflow::event_sources::EventBus::new();
    let scheduled = crate::workflow::event_sources::auto_discover_timers(
        workflow_runner.rhai_scripts(),
        &mut event_bus,
    );
    if !scheduled.is_empty() {
        for (name, interval) in &scheduled {
            tracing::info!(
                "scheduled Rhai workflow '{name}' every {interval}s via @schedule annotation"
            );
        }
    }
    event_bus.start(workflow_runner.clone());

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
    let server = crate::daemon::server::ChatServer::start(
        runtime.clone(),
        daemon_config.port,
        auth_token,
        rx,
    )
    .await?;

    tracing::info!("miumiu daemon started on port {}", server.port);

    // Dream cycle: consolidate and evolve memories. The ChatRuntime already
    // spawns its own background dream cycle in start(), so this is the daemon's
    // explicit cycle with a longer interval to avoid double-processing.
    let mut dream_interval =
        tokio::time::interval(std::time::Duration::from_secs(DREAM_CYCLE_INTERVAL_SECS));
    dream_interval.tick().await; // skip first immediate tick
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
            _ = dream_interval.tick() => {
                match store.maintain(
                    MaintenanceTrigger::ContextCompaction,
                    AuditContext {
                        actor: Some("miumiu-daemon".to_string()),
                        ..Default::default()
                    },
                ).await {
                    Ok(Some(run)) => tracing::info!(
                        "dream cycle completed: selected={} created={}",
                        run.source_ids.len(),
                        run.created_ids.len(),
                    ),
                    Ok(None) => tracing::debug!("dream cycle skipped: no pending memories"),
                    Err(e) => {
                        tracing::warn!("dream cycle failed: {e}");
                    }
                }
                match store.apply_retention(
                    chrono::Utc::now().timestamp_millis(),
                    &crate::memory::semantic::RetentionPolicy::default(),
                    &crate::memory::semantic::MemoryOperationContext {
                        actor: Some("miumiu-daemon".to_string()),
                        reason: Some("scheduled_retention".to_string()),
                        ..Default::default()
                    },
                ).await {
                    Ok(report) if !report.retracted_ids.is_empty() => tracing::info!(
                        retracted = report.retracted_ids.len(),
                        "memory retention completed"
                    ),
                    Ok(_) => tracing::debug!("memory retention found nothing to retract"),
                    Err(error) => tracing::warn!("memory retention failed: {error}"),
                }
            }
            _ = workflow_interval.tick() => {
                for result in workflow_runner.run_due().await {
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
    if let Err(e) = server
        .wait_for_shutdown(std::time::Duration::from_secs(SERVER_SHUTDOWN_TIMEOUT_SECS))
        .await
    {
        tracing::warn!("daemon server shutdown error: {e}");
    }

    // Run cleanup: WAL checkpoint, MCP disconnect, etc.
    event_bus.shutdown().await;
    if let Err(e) = runtime.shutdown(std::time::Duration::from_secs(10)).await {
        tracing::warn!("runtime shutdown error: {e}");
    }

    // Only remove the PID file if it still names this process. Avoids racing
    // with a fresh daemon that may have replaced it after a stale-PID takeover.
    if let Ok(contents) = std::fs::read_to_string(&paths.pid_file) {
        if contents.trim().parse::<u32>().ok() == Some(pid) {
            let _ = std::fs::remove_file(&paths.pid_file);
        }
    }
    Ok(())
}

fn pid_is_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}
