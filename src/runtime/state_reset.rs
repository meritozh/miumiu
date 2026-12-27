//! The one supported way past a store format change: set the whole state directory
//! (runtime store, context store and their capability) aside, so the next start
//! creates fresh stores in this build's formats. Nothing is migrated or deleted.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use mmdb::store_format::{inspect_store_root, StoreLease, StoreRootState};

use crate::memory::paths::RuntimePaths;

/// The command that sets old state aside; named in every format error.
pub const RESET_COMMAND: &str = "miumiu reset";

/// The stores in the state directory and the format each must be in for this build.
fn stores(paths: &RuntimePaths) -> [(&'static str, &str, &'static str); 2] {
    [
        ("runtime store", &paths.runtime_store_dir, crate::runtime::store::RUNTIME_STORE_FORMAT_ID),
        ("context store", &paths.memory_store_dir, mmdb::DATABASE_FORMAT_ID),
    ]
}

/// Fails, naming [`RESET_COMMAND`], when a store was written in a format this build
/// cannot read. Missing and empty stores pass: they are created on open.
pub fn check_store_formats(paths: &RuntimePaths) -> anyhow::Result<()> {
    for (name, root, expected) in stores(paths) {
        if !Path::new(root).exists() {
            continue;
        }
        let found = match inspect_store_root(root)?.state() {
            StoreRootState::Empty => continue,
            StoreRootState::Managed(manifest) if manifest.format_id() == expected => continue,
            StoreRootState::Managed(manifest) => format!("format `{}`", manifest.format_id()),
            StoreRootState::UnrecognizedNonEmpty => "an unrecognized format".to_owned(),
        };
        anyhow::bail!(
            "the {name} at {root} is in {found}, but this build reads `{expected}`. \
             Run `{RESET_COMMAND}` with the daemon stopped to set the old state aside and start fresh."
        );
    }
    Ok(())
}

/// Moves the state directory into `paths.retired_dir` and returns where it went.
/// Fails without changing anything while a daemon holds either store.
pub fn retire_state(paths: &RuntimePaths) -> anyhow::Result<PathBuf> {
    let state = Path::new(&paths.state_dir);
    anyhow::ensure!(state.exists(), "there is no state at {} to reset", state.display());
    let _leases = stores(paths)
        .into_iter()
        .filter(|(_, root, _)| Path::new(root).exists())
        .map(|(name, root, _)| {
            StoreLease::acquire(root).with_context(|| format!("the {name} is in use; stop the daemon first"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let name = state.file_name().context("state directory has no name")?.to_string_lossy();
    let target = Path::new(&paths.retired_dir).join(format!("{name}-{stamp}"));
    std::fs::create_dir_all(&paths.retired_dir)?;
    std::fs::rename(state, &target)
        .with_context(|| format!("moving {} to {}", state.display(), target.display()))?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mmdb::{StateStore, StoreFormatDescriptor};

    #[test]
    fn previous_context_format_requires_reset_even_with_a_current_runtime_store() {
        use mmdb::store_format::{StoreEraId, StoreManifest};
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        drop(crate::runtime::store::open_state_store(&paths.runtime_store_dir).unwrap());
        std::fs::create_dir_all(&paths.memory_store_dir).unwrap();
        StoreManifest::new("mmdb-content-v6", StoreEraId::new()).unwrap().write_new(&paths.memory_store_dir).unwrap();
        let error = check_store_formats(&paths).unwrap_err().to_string();
        assert!(error.contains("mmdb-content-v6") && error.contains(mmdb::DATABASE_FORMAT_ID), "{error}");
        assert!(error.contains(RESET_COMMAND), "{error}");
    }

    #[test]
    fn a_store_in_another_format_is_refused_until_the_state_is_retired() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        // Fresh and current stores pass.
        check_store_formats(&paths).unwrap();
        drop(crate::runtime::store::open_state_store(&paths.runtime_store_dir).unwrap());
        drop(crate::runtime::context::open_database(&paths.memory_store_dir).unwrap());
        check_store_formats(&paths).unwrap();

        // The last runtime format still supported Work turns.
        std::fs::remove_dir_all(&paths.runtime_store_dir).unwrap();
        let old = StoreFormatDescriptor::new("miumiu-runtime-v6").unwrap();
        let held = StateStore::open_path(&paths.runtime_store_dir, 0, &old).unwrap();
        let error = check_store_formats(&paths).unwrap_err().to_string();
        assert!(error.contains("format `miumiu-runtime-v6`"), "{error}");
        assert!(error.contains(RESET_COMMAND), "{error}");

        // A daemon holding a store blocks the reset and changes nothing.
        let busy = retire_state(&paths).unwrap_err().to_string();
        assert!(busy.contains("stop the daemon"), "{busy}");
        assert!(Path::new(&paths.runtime_store_dir).exists());
        drop(held);

        let retired = retire_state(&paths).unwrap();
        assert!(retired.starts_with(&paths.retired_dir) && retired.join("runtime-context-v1").exists());
        assert!(!Path::new(&paths.state_dir).exists());
        paths.bootstrap_directories().unwrap();
        check_store_formats(&paths).unwrap();
        drop(crate::runtime::store::open_state_store(&paths.runtime_store_dir).unwrap());
    }
}
