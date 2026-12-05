use crate::memory::paths::RuntimePaths;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::CommandExt;
use std::time::{Duration, Instant};

const DAEMON_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const DAEMON_READY_IO_TIMEOUT: Duration = Duration::from_millis(250);
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(25);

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
        async fn receive(signal: &mut Option<tokio::signal::unix::Signal>) {
            match signal {
                Some(signal) => {
                    signal.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        }
        if interrupt.is_none() && terminate.is_none() {
            tracing::error!("failed to install daemon shutdown signal handlers");
            let _ = shutdown.send(true);
            return;
        }
        tokio::select! {
            _ = receive(&mut interrupt) => {}
            _ = receive(&mut terminate) => {}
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
    pub pid: Option<u32>,
    pub reason: Option<String>,
}

pub struct ServiceStopResult {
    pub stopped: bool,
    pub pid: Option<u32>,
    pub reason: Option<String>,
}

fn read_pid_file(paths: &RuntimePaths) -> Option<u32> {
    std::fs::read_to_string(&paths.pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

pub(super) fn is_pid_alive(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn service_status(paths: &RuntimePaths) -> ServiceStatusResult {
    miumiu_contracts::daemon::reap_spawned_children();
    if let Some(pid) = read_pid_file(paths) {
        if is_pid_alive(pid) {
            return ServiceStatusResult {
                running: true,
                pid: Some(pid),
            };
        }
    }
    ServiceStatusResult {
        running: false,
        pid: None,
    }
}

pub fn service_start(paths: &RuntimePaths) -> ServiceStartResult {
    let status = service_status(paths);
    if status.running {
        return ServiceStartResult {
            started: false,
            pid: status.pid,
            reason: Some("already running".to_string()),
        };
    }

    // The daemon owns first-run setup before provider credentials exist.
    let daemon_port = match crate::runtime::config::load_daemon_config(paths) {
        Ok(config) => config.port,
        Err(error) => {
            return ServiceStartResult {
                started: false,
                pid: None,
                reason: Some(format!("cannot load daemon config: {error}")),
            };
        }
    };

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return ServiceStartResult {
                started: false,
                pid: None,
                reason: Some(format!("cannot resolve current_exe: {e}")),
            };
        }
    };

    let log_path = std::path::Path::new(&paths.daemon_log);
    if let Some(parent) = log_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return ServiceStartResult {
                started: false,
                pid: None,
                reason: Some(format!("cannot create run dir: {e}")),
            };
        }
    }

    let stdout_log = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        Ok(f) => f,
        Err(e) => {
            return ServiceStartResult {
                started: false,
                pid: None,
                reason: Some(format!(
                    "cannot open daemon log {}: {e}",
                    log_path.display()
                )),
            };
        }
    };
    let stderr_log = match stdout_log.try_clone() {
        Ok(f) => f,
        Err(e) => {
            return ServiceStartResult {
                started: false,
                pid: None,
                reason: Some(format!("cannot clone log handle: {e}")),
            };
        }
    };

    let mut cmd = std::process::Command::new(exe);
    cmd.env("MIUMIU_DAEMON_DATA_ROOT", &paths.root)
        .arg("service")
        .arg("start")
        .arg("--foreground")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(stdout_log))
        .stderr(std::process::Stdio::from(stderr_log));

    // Detach: become a new session leader so SIGHUP from the parent shell does
    // not kill the daemon.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(child) => miumiu_contracts::daemon::SpawnedDaemonChild::new(child),
        Err(e) => {
            return ServiceStartResult {
                started: false,
                pid: None,
                reason: Some(e.to_string()),
            };
        }
    };

    // The PID file is an ownership claim, not a readiness signal. Wait until
    // the daemon has loaded its private memory capability and its health
    // endpoint identifies this MiuMiu build before reporting startup success.
    let deadline = Instant::now() + DAEMON_STARTUP_TIMEOUT;
    let mut observed_pid = None;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            if let Some(pid) = read_pid_file(paths).filter(|p| is_pid_alive(*p)) {
                if daemon_is_ready(paths, daemon_port, pid) {
                    return ServiceStartResult {
                        started: true,
                        pid: Some(pid),
                        reason: None,
                    };
                }
            }
            return ServiceStartResult {
                started: false,
                pid: observed_pid,
                reason: Some(format!("daemon exited before becoming ready ({status})")),
            };
        }
        if let Some(pid) = read_pid_file(paths) {
            if is_pid_alive(pid) {
                observed_pid = Some(pid);
                if daemon_is_ready(paths, daemon_port, pid) {
                    return ServiceStartResult {
                        started: true,
                        pid: Some(pid),
                        reason: None,
                    };
                }
            } else if observed_pid == Some(pid) {
                return ServiceStartResult {
                    started: false,
                    pid: Some(pid),
                    reason: Some("daemon exited before becoming ready".to_string()),
                };
            }
        } else if observed_pid.is_some_and(|pid| !is_pid_alive(pid)) {
            return ServiceStartResult {
                started: false,
                pid: observed_pid,
                reason: Some("daemon exited before becoming ready".to_string()),
            };
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    ServiceStartResult {
        started: false,
        pid: observed_pid,
        reason: Some("daemon failed to become ready within 45s".to_string()),
    }
}

fn daemon_is_ready(paths: &RuntimePaths, port: u16, expected_pid: u32) -> bool {
    if crate::daemon::memory_wire::read_capability(&paths.memory_operator_capability()).is_err() {
        return false;
    }
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, DAEMON_READY_IO_TIMEOUT) else {
        return false;
    };
    if stream
        .set_read_timeout(Some(DAEMON_READY_IO_TIMEOUT))
        .is_err()
        || stream
            .set_write_timeout(Some(DAEMON_READY_IO_TIMEOUT))
            .is_err()
        || stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .is_err()
    {
        return false;
    }
    let mut response = Vec::new();
    if stream.take(64 * 1024).read_to_end(&mut response).is_err() {
        return false;
    }
    health_response_matches(&response, expected_pid)
}

fn health_response_matches(response: &[u8], expected_pid: u32) -> bool {
    let Some(boundary) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let (headers, body_with_separator) = response.split_at(boundary);
    let body = &body_with_separator[4..];
    if !headers.starts_with(b"HTTP/1.1 200") {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|health| {
        matches!(
            health.get("status").and_then(|value| value.as_str()),
            Some("ok" | "setup")
        ) && health.get("version").and_then(|value| value.as_str())
            == Some(env!("CARGO_PKG_VERSION"))
            && health.get("pid").and_then(|value| value.as_u64()) == Some(u64::from(expected_pid))
    })
}

pub async fn service_stop(paths: &RuntimePaths) -> ServiceStopResult {
    miumiu_contracts::daemon::reap_spawned_children();
    let pid = match read_pid_file(paths) {
        Some(p) => p,
        None => {
            return ServiceStopResult {
                stopped: false,
                pid: None,
                reason: Some("not running".to_string()),
            };
        }
    };

    if !is_pid_alive(pid) {
        // Stale PID file; safe to remove only if it still names this dead pid.
        try_remove_pid_file_if_matches(paths, pid);
        return ServiceStopResult {
            stopped: false,
            pid: Some(pid),
            reason: Some("not running (stale pid file removed)".to_string()),
        };
    }

    if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
        return ServiceStopResult {
            stopped: false,
            pid: Some(pid),
            reason: Some(format!(
                "cannot signal daemon {pid}: {}",
                std::io::Error::last_os_error()
            )),
        };
    }

    // Poll for graceful exit.
    let deadline = Instant::now() + DAEMON_STOP_TIMEOUT;
    while Instant::now() < deadline {
        miumiu_contracts::daemon::reap_spawned_children();
        if !is_pid_alive(pid) {
            try_remove_pid_file_if_matches(paths, pid);
            return ServiceStopResult {
                stopped: true,
                pid: Some(pid),
                reason: None,
            };
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // SIGTERM ignored; escalate.
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    if is_pid_alive(pid) {
        return ServiceStopResult {
            stopped: false,
            pid: Some(pid),
            reason: Some(format!("process {pid} survived SIGKILL")),
        };
    }
    try_remove_pid_file_if_matches(paths, pid);
    ServiceStopResult {
        stopped: true,
        pid: Some(pid),
        reason: None,
    }
}

fn try_remove_pid_file_if_matches(paths: &RuntimePaths, pid: u32) {
    if let Ok(contents) = std::fs::read_to_string(&paths.pid_file) {
        if contents.trim().parse::<u32>().ok() == Some(pid) {
            let _ = std::fs::remove_file(&paths.pid_file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_response_identifies_the_exact_daemon_process() {
        let expected_pid = std::process::id();
        let response = |pid| {
            let body = serde_json::json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "pid": pid,
            })
            .to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        };

        assert!(!health_response_matches(
            response(expected_pid.saturating_add(1)).as_bytes(),
            expected_pid,
        ));
        assert!(health_response_matches(
            response(expected_pid).as_bytes(),
            expected_pid,
        ));
    }
}
