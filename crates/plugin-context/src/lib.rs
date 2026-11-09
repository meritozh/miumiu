//! Durable original history and context reads for the MiuMiu harness.
//! The host supplies authenticated access, scheduling and effect admission.
pub mod history;
pub mod read;
pub mod window;
use mmdb::native_memory::MemoryDatabase;
use std::path::Path;

pub fn open_native(path: impl AsRef<Path>) -> anyhow::Result<MemoryDatabase> {
    let path = path.as_ref();
    Ok(match std::fs::symlink_metadata(path) {
        Ok(_) => MemoryDatabase::open_context(path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => MemoryDatabase::create_context(path)?,
        Err(e) => return Err(e.into()),
    })
}
