use anyhow::{bail, ensure, Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub(super) fn resolve() -> Result<PathBuf> {
    resolve_for(&std::env::current_exe()?, || {
        std::env::var_os("MIUMIU_BIN").map(PathBuf::from)
    })
}

fn resolve_for(exe: &Path, development: impl FnOnce() -> Option<PathBuf>) -> Result<PathBuf> {
    if let Some(bundle) = exe.ancestors().find(|dir| {
        dir.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            && exe.starts_with(dir.join("Contents/MacOS"))
    }) {
        let root = bundle.canonicalize()?;
        let helper = root
            .join("Contents/Helpers/miumiu")
            .canonicalize()
            .context("Damaged installation: missing Contents/Helpers/miumiu")?;
        ensure!(
            helper.starts_with(&root) && executable(&helper) && helper != exe.canonicalize()?,
            "Damaged installation: invalid Contents/Helpers/miumiu"
        );
        return Ok(helper);
    }
    if let Some(path) = development().filter(|p| !p.as_os_str().is_empty()) {
        ensure!(
            executable(&path),
            "MIUMIU_BIN is not executable: {}",
            path.display()
        );
        // Even a bare relative override must never reach PATH lookup.
        return Ok(path.canonicalize()?);
    }
    #[cfg(debug_assertions)]
    for profile in ["debug", "release"] {
        let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(profile)
            .join("miumiu");
        if executable(&helper) {
            return Ok(helper.canonicalize()?);
        }
    }
    bail!("Build the miumiu helper and set MIUMIU_BIN")
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn binary(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn bundle_never_consults_development_or_follows_an_escape() {
        let dir = tempfile::tempdir().unwrap();
        let contents = dir.path().join("MiuMiu.app/Contents");
        let exe = contents.join("MacOS/MiuMiu");
        let helper = contents.join("Helpers/miumiu");
        let outside = dir.path().join("miumiu");
        binary(&exe);
        binary(&outside);
        let resolve = || resolve_for(&exe, || panic!("bundle read development override"));
        assert!(resolve().is_err());
        binary(&helper);
        assert_eq!(resolve().unwrap(), helper.canonicalize().unwrap());
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve().is_err());
        fs::remove_file(&helper).unwrap();
        symlink(&outside, &helper).unwrap();
        assert!(resolve().is_err());
        fs::remove_file(&helper).unwrap();
        symlink(&exe, &helper).unwrap();
        assert!(resolve().is_err());
    }

    #[test]
    fn explicit_development_binary_must_be_executable() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("macos-host");
        let helper = dir.path().join("helper");
        let resolve = || resolve_for(&exe, || Some(helper.clone()));
        assert!(resolve().is_err());
        binary(&helper);
        assert_eq!(resolve().unwrap(), helper.canonicalize().unwrap());
    }
}
