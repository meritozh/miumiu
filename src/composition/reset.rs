//! The helper owns state-v2 as one unit, even during onboarding. Reset
//! retires the directory with one rename.
use anyhow::{ensure, Context, Result};
pub use mmdb::store::STORE_FORMAT_ID;
use mmdb::store_format::{require_managed_store, StoreFormatError, StoreLease};
use plugin_config::RuntimePaths;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Refuse a pre-cutover root before serving setup or opening any database.
/// The only database allowed inside the state directory is the kernel store.
pub fn check_store_formats(paths: &RuntimePaths) -> Result<()> {
    let state = Path::new(&paths.state_dir);
    if !state.try_exists()? {
        return Ok(());
    }
    let store = Path::new(&paths.store_dir);
    let current = store.try_exists()?;
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        if entry.path() == store {
            require_managed_store(store, STORE_FORMAT_ID).with_context(|| {
                format!(
                    "invalid {STORE_FORMAT_ID} at {}. Confirm reset in MiuMiu Desktop",
                    store.display()
                )
            })?;
        } else if !current
            || !entry.file_type()?.is_file()
            || entry.file_name() == "memory-operator.capability"
            || entry.file_name() == "memory-operator-v8.capability"
        {
            return Err(StoreFormatError::Invalid("legacy state directory".into())).with_context(|| format!(
                "legacy state at {}. Confirm reset in MiuMiu Desktop before starting {STORE_FORMAT_ID}",
                entry.path().display()
            ));
        }
    }
    Ok(())
}

/// The lock lives beside state so it still excludes another start during
/// a rename. The database lease alone cannot protect the setup phase.
pub(crate) struct StateLease<'a> {
    paths: &'a RuntimePaths,
    _guard: StoreLease,
}

pub(crate) fn state_lease(paths: &RuntimePaths) -> Result<StateLease<'_>> {
    let guard = StoreLease::acquire(&paths.state_dir)
        .context("state is in use. Quit the other MiuMiu instance first")?;
    Ok(StateLease {
        paths,
        _guard: guard,
    })
}

pub fn retire_state(paths: &RuntimePaths) -> Result<PathBuf> {
    state_lease(paths)?.retire_state()
}

impl StateLease<'_> {
    /// Keep ownership through the rename and subsequent bootstrap.
    pub(crate) fn retire_state(&self) -> Result<PathBuf> {
        let paths = self.paths;
        let state = Path::new(&paths.state_dir);
        ensure!(
            state.try_exists()?,
            "there is no state at {} to reset",
            state.display()
        );
        let mut leases = Vec::new();
        for store in [
            PathBuf::from(&paths.store_dir),
            state.join("mmdb-v9"),
            state.join("mmdb-v8"),
        ] {
            if store.try_exists()? {
                leases.push(
                    StoreLease::acquire(store)
                        .context("kernel store is in use. Quit the other MiuMiu instance first")?,
                );
            }
        }
        fs::create_dir_all(&paths.retired_dir)?;
        let name = state
            .file_name()
            .context("missing state directory name")?
            .to_string_lossy();
        let target = Path::new(&paths.retired_dir).join(format!("{name}-{}", uuid::Uuid::now_v7()));
        fs::rename(state, &target)
            .with_context(|| format!("moving {} to {}", state.display(), target.display()))?;
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retirement_preserves_legacy_state_and_leaves_config_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        fs::write(&paths.config, "keep").unwrap();
        for name in ["content-v2", "runtime-context-v1"] {
            fs::create_dir(Path::new(&paths.state_dir).join(name)).unwrap();
        }
        assert!(check_store_formats(&paths)
            .unwrap_err()
            .to_string()
            .contains("Confirm reset"));
        let old = retire_state(&paths).unwrap();
        assert!(old.join("content-v2").exists() && old.join("runtime-context-v1").exists());
        assert_eq!(fs::read_to_string(&paths.config).unwrap(), "keep");
        assert!(!Path::new(&paths.state_dir).exists());
        check_store_formats(&paths).unwrap();
    }

    #[test]
    fn legacy_setup_files_require_explicit_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let old = Path::new(&paths.state_dir).join("memory-operator.capability");
        fs::write(&old, "old").unwrap();
        assert!(check_store_formats(&paths)
            .unwrap_err()
            .to_string()
            .contains("Confirm reset"));
        let retired = retire_state(&paths).unwrap();
        assert_eq!(
            fs::read_to_string(retired.join("memory-operator.capability")).unwrap(),
            "old"
        );
        paths.bootstrap_directories().unwrap();
        check_store_formats(&paths).unwrap();
    }

    #[test]
    fn v9_store_requires_an_explicit_reset_after_its_lease_is_released() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let legacy = Path::new(&paths.state_dir).join("mmdb-v9");
        fs::create_dir(&legacy).unwrap();
        let err = check_store_formats(&paths).unwrap_err().to_string();
        assert!(err.contains("mmdb-v10") && err.contains("Confirm reset"));
        let lease = StoreLease::acquire(&legacy).unwrap();
        assert!(retire_state(&paths).is_err());
        assert!(legacy.is_dir());
        drop(lease);
        assert!(retire_state(&paths).unwrap().join("mmdb-v9").is_dir());
    }

    #[test]
    fn v8_store_and_capability_require_an_explicit_reset_to_v10() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let state = Path::new(&paths.state_dir);
        fs::write(state.join("memory-operator-v8.capability"), "legacy").unwrap();
        let err = check_store_formats(&paths).unwrap_err().to_string();
        assert!(err.contains("mmdb-v10") && err.contains("Confirm reset"));
        fs::create_dir(state.join("mmdb-v8")).unwrap();
        assert!(check_store_formats(&paths).is_err());
        assert!(!Path::new(&paths.store_dir).exists());
        let lease = StoreLease::acquire(state.join("mmdb-v8")).unwrap();
        assert!(retire_state(&paths).is_err());
        drop(lease);
        let old = retire_state(&paths).unwrap();
        assert!(old.join("mmdb-v8").is_dir());
        assert!(old.join("memory-operator-v8.capability").is_file());
        assert!(!state.exists());
        assert_eq!(Path::new(&paths.store_dir), state.join(STORE_FORMAT_ID));
    }

    #[test]
    fn owning_process_can_reset_without_releasing_the_state_lease() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let lease = state_lease(&paths).unwrap();
        lease.retire_state().unwrap();
        paths.bootstrap_directories().unwrap();
        let error = retire_state(&paths).unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(StoreFormatError::Busy(_))
        ));
        drop(lease);
        retire_state(&paths).unwrap();
    }

    #[test]
    fn reset_excludes_onboarding_and_open_kernel_stores() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let setup = state_lease(&paths).unwrap();
        assert!(retire_state(&paths).is_err());
        drop(setup);
        let store = mmdb::Store::create(&paths.store_dir).unwrap();
        check_store_formats(&paths).unwrap();
        assert!(retire_state(&paths).is_err());
        drop(store);
        let retired = retire_state(&paths).unwrap();
        require_managed_store(retired.join(STORE_FORMAT_ID), STORE_FORMAT_ID).unwrap();
    }
}
