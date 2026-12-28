//! Take ownership before constructing Tokio or launching any tools.
use super::{phase::Core, server};
use crate::composition::reset;
use anyhow::{ensure, Context, Result};
use miumiu_client::rpc::EXIT_LEASE_BUSY;
use mmdb::store_format::StoreFormatError;
use plugin_config::RuntimePaths;
use std::{
    io,
    os::unix::{
        io::{AsRawFd, FromRawFd, OwnedFd},
        net::UnixStream,
    },
    time::{Duration, Instant},
};
use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

fn take_socket(fd: OwnedFd) -> io::Result<UnixStream> {
    // SAFETY: fcntl borrows the inherited slot. Only the new close-on-exec
    // descriptor is transferred to UnixStream, then the original is dropped.
    let socket = unsafe {
        let private = libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64);
        if private < 0 {
            return Err(io::Error::last_os_error());
        }
        UnixStream::from_raw_fd(private)
    };
    drop(fd);
    // SAFETY: the helper has exclusive use of stdin. If open itself filled
    // slot zero we must leave it open for all subsequently launched tools.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
        if null < 0 {
            return Err(io::Error::last_os_error());
        }
        if null != libc::STDIN_FILENO {
            let null = OwnedFd::from_raw_fd(null);
            if libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// This entry runs once per helper process. The watchdog remains armed
/// through runtime destruction, including any stuck blocking workers.
pub fn run_helper(fd: OwnedFd) -> Result<i32> {
    let socket = take_socket(fd).context("taking inherited RPC socket")?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .with_ansi(false)
        .with_writer(io::stderr)
        .init();
    let root = std::env::var("MIUMIU_DAEMON_DATA_ROOT").context("missing helper data root")?;
    ensure!(!root.trim().is_empty(), "empty helper data root");
    let paths = RuntimePaths::resolve(&root);
    std::fs::create_dir_all(&paths.root)?;
    let lease = match reset::state_lease(&paths) {
        Ok(lease) => lease,
        Err(error) if matches!(error.downcast_ref(), Some(StoreFormatError::Busy(_))) => {
            return Ok(EXIT_LEASE_BUSY)
        }
        Err(error) => return Err(error),
    };
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let stream = tokio::net::UnixStream::from_std(socket)?;
        let stop = CancellationToken::new();
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        watchdog(stop.clone())?;
        let signal_stop = stop.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = interrupt.recv() => {},
                _ = terminate.recv() => {},
            }
            signal_stop.cancel();
        });
        server::serve(
            stream,
            &paths,
            &lease,
            stop,
            Core::start(&paths, crate::llm::magpie::Upstream::magpie()),
        )
        .await
    })?;
    Ok(0)
}

fn watchdog(stop: CancellationToken) -> io::Result<()> {
    let budget = std::env::var("MIUMIU_RPC_WATCHDOG_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(10));
    // Register before serving. Waking this OS thread and timing the drain
    // requires neither a Tokio worker nor its timer driver.
    std::thread::Builder::new()
        .name("core-watchdog".into())
        .spawn(move || {
            futures::executor::block_on(stop.cancelled_owned());
            let start = Instant::now();
            while let Some(remaining) = budget.checked_sub(start.elapsed()) {
                std::thread::sleep(remaining);
            }
            eprintln!("core shutdown watchdog expired after {budget:?}");
            std::process::exit(1);
        })?;
    Ok(())
}
