use crate::memory::paths::RuntimePaths;
use miumiu_contracts::daemon::{
    is_pid_alive, read_capability, read_pid_file, reap_spawned_children, spawn_daemon_process,
    try_remove_pid_file_if_matches, SpawnedDaemonChild, DAEMON_STOP_TIMEOUT,
};
use std::path::Path;
use std::time::{Duration, Instant};

const DAEMON_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const DAEMON_READY_IO_TIMEOUT: Duration = Duration::from_millis(250);

/// Foreground service entry shared by both executable targets. A desktop
/// subprocess must enter this path before creating a desktop application.
pub async fn run_foreground(paths: RuntimePaths) -> anyhow::Result<()> {
    paths.bootstrap_directories()?;
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let signals = tokio::spawn(async move {
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        if interrupt.is_none() && terminate.is_none() {
            tracing::error!("failed to install daemon shutdown signal handlers");
            let _ = shutdown.send(true);
            return;
        }
        tokio::select! {
            _ = async { if let Some(s) = interrupt.as_mut() { s.recv().await; } else { std::future::pending::<()>().await; } } => {}
            _ = async { if let Some(s) = terminate.as_mut() { s.recv().await; } else { std::future::pending::<()>().await; } } => {}
        }
        let _ = shutdown.send(true);
    });
    let result = super::r#loop::run_daemon_loop(paths, receiver).await;
    signals.abort();
    let _ = signals.await;
    result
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
        Err((pid, reason)) => ServiceStartResult {
            started: false,
            was_running: false,
            pid,
            reason: Some(reason),
        },
    }
}

async fn try_start(paths: &RuntimePaths) -> Result<u32, (Option<u32>, String)> {
    // The daemon would refuse these stores too, but only its log would say why.
    crate::runtime::state_reset::check_store_formats(paths).map_err(|e| (None, format!("{e:#}")))?;
    let daemon_port = crate::runtime::config::load_daemon_config(paths)
        .map_err(|e| (None, format!("cannot load daemon config: {e}")))?
        .port;
    let exe = std::env::current_exe()
        .map_err(|e| (None, format!("cannot resolve current_exe: {e}")))?;
    let child = spawn_daemon_process(&exe, &paths.root, &paths.daemon_log)
        .map_err(|e| (None, e.to_string()))?;
    let mut child = SpawnedDaemonChild::new(child);

    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(DAEMON_READY_IO_TIMEOUT)
        .build()
        .map_err(|e| (None, e.to_string()))?;
    let pid_path = Path::new(&paths.pid_file);
    let deadline = tokio::time::Instant::now() + DAEMON_STARTUP_TIMEOUT;
    let mut observed_pid = None;

    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(exit)) = child.try_wait() {
            if let Some(pid) = read_pid_file(pid_path).filter(|p| is_pid_alive(*p)) {
                if daemon_is_ready(&http, paths, daemon_port, pid).await {
                    return Ok(pid);
                }
            }
            return Err((
                observed_pid,
                format!("daemon exited before becoming ready ({exit})"),
            ));
        }
        match read_pid_file(pid_path) {
            Some(pid) if is_pid_alive(pid) => {
                observed_pid = Some(pid);
                if daemon_is_ready(&http, paths, daemon_port, pid).await {
                    return Ok(pid);
                }
            }
            Some(pid) if observed_pid == Some(pid) => {
                return Err((Some(pid), "daemon exited before becoming ready".into()));
            }
            None if observed_pid.is_some_and(|pid| !is_pid_alive(pid)) => {
                return Err((observed_pid, "daemon exited before becoming ready".into()));
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err((
        observed_pid,
        "daemon failed to become ready within 45s".into(),
    ))
}

async fn daemon_is_ready(
    http: &reqwest::Client,
    paths: &RuntimePaths,
    port: u16,
    expected_pid: u32,
) -> bool {
    if read_capability(&paths.memory_operator_capability()).is_err() {
        return false;
    }
    let Ok(resp) = http.get(format!("http://127.0.0.1:{port}/health")).send().await else {
        return false;
    };
    if resp.status() != reqwest::StatusCode::OK {
        return false;
    }
    let Ok(health) = resp.json::<serde_json::Value>().await else {
        return false;
    };
    matches!(health["status"].as_str(), Some("ok" | "setup"))
        && health["version"].as_str() == Some(env!("CARGO_PKG_VERSION"))
        && health["pid"].as_u64() == Some(u64::from(expected_pid))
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
