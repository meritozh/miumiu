use miumiu_client::{Client, Error as ClientError};
use plugin_config::RuntimePaths;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Connection owner for standalone NSH runs (`nsh run`,
/// `nsh dev`, `nsh package`, and `miumiu-desktop`).
pub struct LocalDaemonHost {
    paths: RuntimePaths,
    client: tokio::sync::OnceCell<Client>,
}

impl LocalDaemonHost {
    /// Constructs a host using `MIUMIU_DESKTOP_DATA_ROOT`, then
    /// `MIUMIU_DAEMON_DATA_ROOT`, or [`RuntimePaths::default_root`].
    pub fn from_env() -> Self {
        let root = std::env::var("MIUMIU_DESKTOP_DATA_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("MIUMIU_DAEMON_DATA_ROOT")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .unwrap_or_else(RuntimePaths::default_root);
        Self::with_paths(RuntimePaths::resolve(&root))
    }

    /// Constructs a host bound to explicit [`RuntimePaths`].
    pub fn with_paths(paths: RuntimePaths) -> Self {
        Self {
            paths,
            client: tokio::sync::OnceCell::new(),
        }
    }

    async fn connect(&self) -> miumiu_client::Result<Client> {
        // Attaching to a verified, already running service needs no binary.
        let missing = match resolve_daemon_binary() {
            Ok(exe) => return Client::connect_or_start(&self.paths, &exe).await,
            Err(error) => error,
        };
        match Client::connect(&self.paths).await {
            Err(ClientError::Transport(e)) if e.is_connect() => Err(missing.into()),
            result => result,
        }
    }

    pub(crate) async fn client(&self) -> miumiu_client::Result<Client> {
        self.client
            .get_or_try_init(|| self.connect())
            .await
            .cloned()
    }
}

fn resolve_daemon_binary() -> anyhow::Result<PathBuf> {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    resolve_daemon_binary_with(
        std::env::var("MIUMIU_BIN").ok().as_deref(),
        std::env::current_exe().ok().as_deref(),
        std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .as_deref(),
        repo_root.as_deref(),
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
    )
}

fn resolve_daemon_binary_with(
    explicit_bin: Option<&str>,
    current_exe: Option<&Path>,
    cargo_target_dir: Option<&Path>,
    repo_root: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
    home_dir: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    if let Some(explicit) = explicit_bin.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(explicit);
        anyhow::ensure!(
            candidate.is_file(),
            "MIUMIU_BIN points to missing file `{}`",
            candidate.display()
        );
        return Ok(candidate);
    }
    if let Some(exe) = current_exe.filter(|e| {
        e.file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| matches!(s, "miumiu" | "miumiu-desktop"))
            && is_executable_file(e)
    }) {
        return Ok(exe.to_path_buf());
    }
    let current_canon = current_exe.and_then(|p| std::fs::canonicalize(p).ok());
    let valid_candidate = |p: &Path| {
        is_executable_file(p)
            && current_exe.is_none_or(|exe| {
                p != exe
                    && match (std::fs::canonicalize(p).ok(), &current_canon) {
                        (Some(a), Some(b)) => a != *b,
                        _ => true,
                    }
            })
    };

    let mut candidates = Vec::new();
    if let Some(dir) = current_exe.and_then(Path::parent) {
        candidates.push(dir.join("miumiu"));
        if let Some(contents) = dir.parent() {
            candidates.push(contents.join("Resources/miumiu"));
        }
    }
    for root in cargo_target_dir
        .filter(|p| !p.as_os_str().is_empty())
        .into_iter()
        .map(Path::to_path_buf)
        .chain(repo_root.map(|r| r.join("target")))
    {
        if let Some(built) = [
            "release/miumiu-desktop",
            "debug/miumiu-desktop",
            "release/miumiu",
            "debug/miumiu",
        ]
        .into_iter()
        .map(|rel| root.join(rel))
        .filter(|p| is_executable_file(p))
        .max_by_key(|p| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        }) {
            candidates.push(built);
        }
    }
    if let Some(path) = path_env {
        candidates.extend(std::env::split_paths(path).map(|d| d.join("miumiu")));
    }
    if let Some(home) = home_dir {
        candidates.push(home.join(".cargo/bin/miumiu"));
    }
    candidates.extend([
        PathBuf::from("/opt/homebrew/bin/miumiu"),
        PathBuf::from("/usr/local/bin/miumiu"),
    ]);

    candidates
        .into_iter()
        .find(|c| valid_candidate(c))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not locate the `miumiu` daemon binary; build it with `cargo build --bin miumiu`, install it on PATH, or set MIUMIU_BIN"
            )
        })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolve_daemon_binary_handles_explicit_and_target_paths() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let write_exec = |p: &Path| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        };
        let (dbg, dbg_desktop) = (
            dir.join("target/debug/miumiu"),
            dir.join("target/debug/miumiu-desktop"),
        );
        write_exec(&dbg);
        let missing = dir.join("missing");
        assert!(resolve_daemon_binary_with(
            Some(missing.to_str().unwrap()),
            None,
            None,
            None,
            None,
            None
        )
        .unwrap_err()
        .to_string()
        .contains("MIUMIU_BIN"));
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(Path::new("/tmp/nsh-app-host")),
                None,
                Some(&dir),
                None,
                None
            )
            .unwrap(),
            dbg
        );

        write_exec(&dbg_desktop);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dbg_desktop)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(Path::new("/tmp/nsh-app-host")),
                None,
                Some(&dir),
                None,
                None
            )
            .unwrap(),
            dbg_desktop
        );
        std::fs::remove_file(&dbg).unwrap();
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(Path::new("/tmp/nsh-app-host")),
                None,
                Some(&dir),
                None,
                None
            )
            .unwrap(),
            dbg_desktop
        );

        let (self_desktop, sibling_miumiu, path_miumiu, explicit_miumiu) = (
            dir.join("app-bin/miumiu-desktop"),
            dir.join("app-bin/miumiu"),
            dir.join("path-bin/miumiu"),
            dir.join("explicit-miumiu"),
        );
        for p in [
            &self_desktop,
            &sibling_miumiu,
            &path_miumiu,
            &explicit_miumiu,
        ] {
            write_exec(p);
        }
        let path_bin = dir.join("path-bin");
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(&self_desktop),
                None,
                Some(&dir),
                Some(path_bin.as_os_str()),
                None
            )
            .unwrap(),
            self_desktop
        );
        assert_eq!(
            resolve_daemon_binary_with(
                None,
                Some(&sibling_miumiu),
                None,
                Some(&dir),
                Some(path_bin.as_os_str()),
                None
            )
            .unwrap(),
            sibling_miumiu
        );
        assert_eq!(
            resolve_daemon_binary_with(
                Some(explicit_miumiu.to_str().unwrap()),
                Some(&self_desktop),
                None,
                Some(&dir),
                Some(path_bin.as_os_str()),
                None
            )
            .unwrap(),
            explicit_miumiu
        );
        assert!(resolve_daemon_binary_with(
            None,
            Some(Path::new("/tmp/nsh-app-host")),
            None,
            None,
            None,
            None
        )
        .unwrap_err()
        .to_string()
        .contains("MIUMIU_BIN"));
    }
}
