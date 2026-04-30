use crate::memory::paths::RuntimePaths;
use std::fs::OpenOptions;
use std::io::Write;
use tokio::sync::watch;

const DREAM_CYCLE_INTERVAL_SECS: u64 = 300;
const DEFAULT_PORT: u16 = 3141;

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

    let runtime = crate::runtime::chat_runtime::ChatRuntime::start(&paths).await?;
    let store = runtime.store.clone();

    let (tx, rx) = watch::channel(false);
    let server = crate::daemon::server::ChatServer::start(runtime, DEFAULT_PORT, rx).await?;

    tracing::info!("miumiu daemon started on port {}", server.port);

    let mut dream_interval =
        tokio::time::interval(std::time::Duration::from_secs(DREAM_CYCLE_INTERVAL_SECS));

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
