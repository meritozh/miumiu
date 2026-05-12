use crate::memory::paths::RuntimePaths;
use std::os::unix::process::CommandExt;
use std::time::{Duration, Instant};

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

fn is_pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

pub fn service_status(paths: &RuntimePaths) -> ServiceStatusResult {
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
    cmd.arg("service")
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

    if let Err(e) = cmd.spawn() {
        return ServiceStartResult {
            started: false,
            pid: None,
            reason: Some(e.to_string()),
        };
    }

    // The wrapper PID returned by spawn() is the short-lived intermediate;
    // wait briefly for the daemon itself to write the PID file, then return
    // that.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(pid) = read_pid_file(paths) {
            if is_pid_alive(pid) {
                return ServiceStartResult {
                    started: true,
                    pid: Some(pid),
                    reason: None,
                };
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    ServiceStartResult {
        started: false,
        pid: None,
        reason: Some("daemon failed to write PID file within 3s".to_string()),
    }
}

pub async fn service_stop(paths: &RuntimePaths) -> ServiceStopResult {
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

    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }

    // Poll for graceful exit.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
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
