//! The sole inherited capability is a private Unix socket in slot 3.
use plugin_config::RuntimePaths;
use std::{
    fs::OpenOptions,
    io,
    os::unix::{fs::OpenOptionsExt, io::AsRawFd, net::UnixStream},
    path::Path,
    process::Stdio,
};
use tokio::process::{Child, Command};

pub struct SpawnedCore {
    pub child: Child,
    pub stream: tokio::net::UnixStream,
}

/// Call inside a Tokio runtime. The supervisor owns and reaps the returned child.
pub fn spawn_helper(paths: &RuntimePaths, exe: &Path) -> io::Result<SpawnedCore> {
    spawn_helper_command(paths, Command::new(exe))
}

/// Configure child-only environment overrides without mutating the host process.
pub fn spawn_helper_command(paths: &RuntimePaths, mut command: Command) -> io::Result<SpawnedCore> {
    const SLOT: i32 = 3;
    // UnixStream::pair creates an anonymous AF_UNIX/SOCK_STREAM socketpair
    // with close-on-exec set on both endpoints. Never clear it in the parent.
    let (parent, peer) = UnixStream::pair()?;
    parent.set_nonblocking(true)?;
    let stream = tokio::net::UnixStream::from_std(parent)?;
    std::fs::create_dir_all(&paths.run_dir)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&paths.daemon_log)?;
    command
        .arg("--rpc-fd")
        .arg(SLOT.to_string())
        .env("MIUMIU_DAEMON_DATA_ROOT", &paths.root)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let fd = peer.as_raw_fd();
    // SAFETY: peer lives through spawn. Only async-signal-safe syscalls run
    // after fork. dup2 clears CLOEXEC except when oldfd == newfd.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1
                || libc::dup2(fd, SLOT) == -1
                || (fd == SLOT && libc::fcntl(SLOT, libc::F_SETFD, 0) == -1)
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    Ok(SpawnedCore { child, stream })
}
