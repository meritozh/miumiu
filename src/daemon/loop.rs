use crate::memory::paths::RuntimePaths;
use tokio::sync::watch;

const DREAM_CYCLE_INTERVAL_SECS: u64 = 300;
const DEFAULT_PORT: u16 = 3141;

pub async fn run_daemon_loop(
    paths: RuntimePaths,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let runtime = crate::runtime::chat_runtime::ChatRuntime::start(&paths).await?;
    let store = runtime.store.clone();

    let (tx, rx) = watch::channel(false);
    let server = crate::daemon::server::ChatServer::start(runtime, DEFAULT_PORT, rx).await?;

    tracing::info!("miumiu daemon started on port {}", server.port);

    let pid = std::process::id();
    std::fs::write(&paths.pid_file, pid.to_string())?;

    let mut dream_interval = tokio::time::interval(
        std::time::Duration::from_secs(DREAM_CYCLE_INTERVAL_SECS),
    );

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                tracing::info!("shutdown signal received");
                let _ = tx.send(true);
                break;
            }
            _ = dream_interval.tick() => {
                let now_ts = chrono::Utc::now().timestamp_millis();
                match crate::daemon::dream_cycle::run_dream_cycle(
                    &store, &paths, now_ts,
                ).await {
                    Ok(result) => {
                        tracing::info!(
                            "dream cycle completed: selected={} merged={} in {}ms",
                            result.selected, result.merged, result.duration_ms,
                        );
                    }
                    Err(e) => {
                        tracing::warn!("dream cycle failed: {e}");
                    }
                }
            }
        }
    }

    let _ = std::fs::remove_file(&paths.pid_file);
    Ok(())
}
