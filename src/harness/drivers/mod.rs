//! The external attempt driver and its executable identity.
use crate::agents::acp;

pub(crate) use acp::{driver_for, Env};
#[cfg(test)]
pub(crate) use acp::{peer as acp_peer, AcpDriver};
pub(crate) use miumiu_contracts::harness::NativeBinding;

use super::driver::DriverEvent;
use anyhow::{Context, Result};
use std::{os::unix::fs::MetadataExt, path::PathBuf, time::SystemTime};
use tokio::sync::mpsc;

pub(crate) async fn emit(
    events: &mpsc::Sender<DriverEvent>,
    event: DriverEvent,
) -> Result<()> {
    events
        .send(event)
        .await
        .context("attempt event sink closed")
}

pub(crate) fn hash(data: impl AsRef<[u8]>) -> String {
    blake3::hash(data.as_ref()).to_hex().to_string()
}

/// One file a driver's process starts from: its canonical path, inode,
/// and the times its content and its inode last changed. A package manager
/// may restore an archive's modification time, but replacing or rewriting
/// the file always moves the inode change time.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct Stamped {
    path: PathBuf,
    inode: u64,
    modified: SystemTime,
    changed: (i64, i64),
}

/// The files a driver's process starts from, as the file system names
/// them now.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Stamp(Vec<Stamped>);

impl Stamp {
    pub(crate) fn of(files: Vec<PathBuf>) -> Result<Self> {
        let stamped = files.into_iter().map(|file| {
            let path = file.canonicalize()?;
            let meta = path.metadata()?;
            anyhow::Ok(Stamped {
                inode: meta.ino(),
                modified: meta.modified()?,
                changed: (meta.ctime(), meta.ctime_nsec()),
                path,
            })
        });
        Ok(Self(stamped.collect::<Result<_>>()?))
    }
}
