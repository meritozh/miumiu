use crate::memory::paths::RuntimePaths;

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
    let exe = std::env::current_exe().unwrap_or_default();
    let child = std::process::Command::new(exe)
        .arg("service")
        .arg("start")
        .arg("--foreground")
        .spawn();
    match child {
        Ok(c) => ServiceStartResult {
            started: true,
            pid: Some(c.id()),
            reason: None,
        },
        Err(e) => ServiceStartResult {
            started: false,
            pid: None,
            reason: Some(e.to_string()),
        },
    }
}

pub async fn service_stop(paths: &RuntimePaths) -> ServiceStopResult {
    if let Some(pid) = read_pid_file(paths) {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if is_pid_alive(pid) {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
        let _ = std::fs::remove_file(&paths.pid_file);
        ServiceStopResult {
            stopped: true,
            pid: Some(pid),
            reason: None,
        }
    } else {
        ServiceStopResult {
            stopped: false,
            pid: None,
            reason: Some("not running".to_string()),
        }
    }
}
