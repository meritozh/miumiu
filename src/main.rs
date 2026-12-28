//! Private helper entry. Take the inherited descriptor before starting Tokio.
use anyhow::Context;
use std::os::fd::{FromRawFd, OwnedFd};

fn main() {
    let mut args = std::env::args_os().skip(1);
    let result = args
        .next()
        .filter(|flag| flag == "--rpc-fd")
        .and_then(|_| args.next())
        .and_then(|fd| fd.to_str()?.parse().ok())
        .filter(|&fd| fd >= 3 && args.next().is_none())
        // SAFETY: before any runtime or threads start, the helper owns
        // the valid non-stdio descriptor inherited from its parent.
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0)
        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
        .context("expected --rpc-fd <fd>")
        .and_then(miumiu::rpc::run_helper);
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("core failed: {error:#}");
            std::process::exit(1);
        }
    }
}
