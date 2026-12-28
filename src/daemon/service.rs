use miumiu_client::daemon::{
    is_pid_alive, read_pid_file, reap_spawned_children, try_remove_pid_file_if_matches,
};
use plugin_config::RuntimePaths;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

/// Budget for graceful shutdown before reporting a timeout to the CLI.
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(25);

/// Foreground service entry shared by the CLI and the desktop subprocess.
pub async fn run_foreground(paths: RuntimePaths) -> anyhow::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let shutdown = CancellationToken::new();
    let daemon = super::r#loop::run_daemon_loop(paths, shutdown.clone());
    tokio::pin!(daemon);
    tokio::select! {
        result = &mut daemon => return result,
        _ = interrupt.recv() => {},
        _ = terminate.recv() => {},
    }
    shutdown.cancel();
    daemon.await
}

pub struct ServiceStatusResult {
    pub running: bool,
    pub pid: Option<u32>,
}

pub struct ServiceStartResult {
    pub started: bool,
    /// A daemon was already running, so none was started; `started` is false.
    pub was_running: bool,
    pub pid: Option<u32>,
    pub reason: Option<String>,
}

pub struct ServiceStopResult {
    pub stopped: bool,
    /// Nothing was running, so there was nothing to stop; `stopped` is false.
    pub was_not_running: bool,
    pub pid: Option<u32>,
    pub reason: Option<String>,
}

pub fn service_status(paths: &RuntimePaths) -> ServiceStatusResult {
    reap_spawned_children();
    match read_pid_file(Path::new(&paths.pid_file)).filter(|pid| is_pid_alive(*pid)) {
        Some(pid) => ServiceStatusResult {
            running: true,
            pid: Some(pid),
        },
        None => ServiceStatusResult {
            running: false,
            pid: None,
        },
    }
}

pub async fn service_start(paths: &RuntimePaths) -> ServiceStartResult {
    let status = service_status(paths);
    if status.running {
        return ServiceStartResult {
            started: false,
            was_running: true,
            pid: status.pid,
            reason: Some("already running".into()),
        };
    }
    match try_start(paths).await {
        Ok(pid) => ServiceStartResult {
            started: true,
            was_running: false,
            pid: Some(pid),
            reason: None,
        },
        Err(error) => ServiceStartResult {
            started: false,
            was_running: false,
            pid: service_status(paths).pid,
            reason: Some(format!("{error:#}")),
        },
    }
}

async fn try_start(paths: &RuntimePaths) -> anyhow::Result<u32> {
    // Surface a format error here as well as in the child's daemon log.
    crate::composition::reset::check_store_formats(paths)?;
    let client = miumiu_client::Client::connect_or_start(paths, &std::env::current_exe()?).await?;
    let pid = client.health().await?.pid;
    anyhow::ensure!(
        service_status(paths).pid == Some(pid),
        "daemon PID mismatch"
    );
    Ok(pid)
}

pub async fn service_stop(paths: &RuntimePaths) -> ServiceStopResult {
    reap_spawned_children();
    let pid_path = Path::new(&paths.pid_file);
    let Some(pid) = read_pid_file(pid_path) else {
        return ServiceStopResult {
            stopped: false,
            was_not_running: true,
            pid: None,
            reason: Some("not running".into()),
        };
    };
    if !is_pid_alive(pid) {
        try_remove_pid_file_if_matches(pid_path, pid);
        return ServiceStopResult {
            stopped: false,
            was_not_running: true,
            pid: Some(pid),
            reason: Some("not running (stale pid file removed)".into()),
        };
    }
    if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
        return ServiceStopResult {
            stopped: false,
            was_not_running: false,
            pid: Some(pid),
            reason: Some(format!(
                "cannot signal daemon {pid}: {}",
                std::io::Error::last_os_error()
            )),
        };
    }
    let deadline = Instant::now() + DAEMON_STOP_TIMEOUT;
    while Instant::now() < deadline {
        reap_spawned_children();
        if !is_pid_alive(pid) {
            try_remove_pid_file_if_matches(pid_path, pid);
            return ServiceStopResult {
                stopped: true,
                was_not_running: false,
                pid: Some(pid),
                reason: None,
            };
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    if is_pid_alive(pid) {
        return ServiceStopResult {
            stopped: false,
            was_not_running: false,
            pid: Some(pid),
            reason: Some(format!("process {pid} survived SIGKILL")),
        };
    }
    try_remove_pid_file_if_matches(pid_path, pid);
    ServiceStopResult {
        stopped: true,
        was_not_running: false,
        pid: Some(pid),
        reason: None,
    }
}
