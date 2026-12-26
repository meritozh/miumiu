//! Resolve executables and prepare the only environment an adapter may inherit.
use crate::{harness::permission::ModeRow, tools::sandbox::Sandbox};
use acp_core::{
    acp::{Client, DynConnectTo},
    HarnessConfig, PermissionMode,
};
use anyhow::{anyhow, Result};
use std::{
    ffi::{OsStr, OsString},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub(crate) struct Env {
    pub vars: Vec<(OsString, OsString)>,
    pub home: Option<PathBuf>,
}

pub(super) enum Containment {
    Profile,
    OwnSandbox,
}

pub(super) type Agent = DynConnectTo<Client>;
pub(super) trait Connect: Send + Sync {
    fn executable(&self) -> Result<&Path>;
    fn connect(&self, cwd: &Path, row: ModeRow, permission: PermissionMode) -> Result<Agent>;
    fn version(&self) -> Option<futures::future::BoxFuture<'_, Result<String>>> {
        None
    }
}

pub(super) struct Command {
    executable: std::result::Result<PathBuf, String>,
    pub config: HarnessConfig,
}

impl Command {
    pub fn new(command: &str, extra: &[String], env: &Env, containment: Containment, sandbox: &Sandbox) -> Self {
        let path = env
            .vars
            .iter()
            .find(|(name, _)| name == "PATH")
            .map(|(_, value)| value.as_os_str());
        let mut executable = resolve(command, path, env.home.as_deref());
        let mut config = HarnessConfig::new().with_clear_env(true);
        if let Ok(binary) = &executable {
            config.binary_path = Some(binary.clone());
        }
        for (key, value) in environment(env.vars.clone(), extra, executable.as_deref().ok()) {
            let Ok(value) = value.into_string() else {
                executable = Err(format!("non-UTF-8 environment value for {key:?}"));
                break;
            };
            config.env.insert(key.to_string_lossy().into_owned(), value);
        }
        if matches!(containment, Containment::Profile) {
            match sandbox.agent_confinement().and_then(|p| p.argv()) {
                Ok(wrapper) => config.command_wrapper = wrapper,
                Err(error) => executable = Err(format!("{error:#}")),
            }
        }
        Self { executable, config }
    }

    pub fn executable(&self) -> Result<&Path> {
        self.executable.as_deref().map_err(|error| anyhow!("{error}"))
    }
}

/// What an agent always inherits from the daemon, besides what its entry's
/// `env` names: where it finds its own data and tools, and its locale. The
/// directory its executable is in joins `PATH`.
const AGENT_ENV: [&str; 7] = ["HOME", "PATH", "LANG", "TMPDIR", "USER", "LOGNAME", "SHELL"];
/// Where `command` resolves: itself if absolute, else the first executable
/// file of that name on `path`, then in the owner's `~/.local/bin`, then
/// `/opt/homebrew/bin` and `/usr/local/bin`.
pub(in crate::harness::drivers) fn resolve(
    command: &str,
    path: Option<&OsStr>,
    home: Option<&Path>,
) -> std::result::Result<PathBuf, String> {
    let named = Path::new(command);
    if named.is_absolute() {
        return executable_file(named)
            .then(|| named.to_owned())
            .ok_or_else(|| format!("{command} is not an executable file"));
    }
    if named.components().count() != 1 {
        return Err(format!("command {command} is neither an absolute path nor a bare name"));
    }
    let searched: Vec<PathBuf> = path
        .map(|path| std::env::split_paths(path).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(home.map(|home| home.join(".local/bin")))
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from))
        .collect();
    searched
        .iter()
        .map(|directory| directory.join(named))
        .find(|candidate| executable_file(candidate))
        .ok_or_else(|| {
            format!("{command} was not found on the daemon's PATH, in ~/.local/bin, /opt/homebrew/bin or /usr/local/bin")
        })
}

fn executable_file(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// The variables of `daemon` an agent inherits: `AGENT_ENV` and the names in
/// `extra`, with the directory of `executable` added to the end of `PATH`.
pub(in crate::harness::drivers) fn environment(
    daemon: Vec<(OsString, OsString)>,
    extra: &[String],
    executable: Option<&Path>,
) -> Vec<(OsString, OsString)> {
    let mut kept: Vec<(OsString, OsString)> = daemon
        .into_iter()
        .filter(|(name, _)| {
            name.to_str()
                .is_some_and(|name| AGENT_ENV.contains(&name) || extra.iter().any(|extra| extra == name))
        })
        .collect();
    let Some(directory) = executable.and_then(Path::parent) else {
        return kept;
    };
    match kept.iter_mut().find(|(name, _)| name == "PATH") {
        Some((_, path)) => {
            let mut directories: Vec<PathBuf> = std::env::split_paths(path).collect();
            if !directories.iter().any(|known| known == directory) {
                directories.push(directory.to_owned());
                if let Ok(joined) = std::env::join_paths(directories) {
                    *path = joined;
                }
            }
        }
        None => kept.push(("PATH".into(), directory.as_os_str().to_owned())),
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    /// A bare command is looked up on `PATH`, then in `~/.local/bin` and the
    /// usual install directories; an absolute one must be an executable file.
    #[test]
    fn a_command_resolves_on_the_path_then_in_the_install_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let (on_path, home) = (tmp.path().join("bin"), tmp.path().join("home"));
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::fs::create_dir_all(&on_path).unwrap();
        let script = |path: &Path| {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script(&home.join(".local/bin/agent"));
        let path = on_path.as_os_str();
        assert_eq!(resolve("agent", Some(path), Some(&home)), Ok(home.join(".local/bin/agent")));
        script(&on_path.join("agent"));
        assert_eq!(resolve("agent", Some(path), Some(&home)), Ok(on_path.join("agent")));
        assert!(resolve("missing-agent", Some(path), Some(&home))
            .unwrap_err()
            .contains("was not found"));
        std::fs::write(tmp.path().join("plain"), "").unwrap();
        assert!(
            resolve(tmp.path().join("plain").to_str().unwrap(), None, None).is_err(),
            "a file that is not executable"
        );
        assert!(resolve("bin/agent", Some(path), None).unwrap_err().contains("neither"));
    }

    /// An agent inherits its fixed variables and the configured names only, and
    /// its executable's directory joins the end of `PATH`.
    #[test]
    fn an_agent_inherits_its_variables_and_finds_its_own_directory() {
        let daemon = vars(&[
            ("HOME", "/owner"),
            ("PATH", "/usr/bin:/bin"),
            ("LANG", "C"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("GEMINI_PROFILE", "work"),
        ]);
        let kept = environment(
            daemon.clone(),
            &["GEMINI_PROFILE".into()],
            Some(Path::new("/owner/.local/bin/agy")),
        );
        assert_eq!(
            kept,
            vars(&[
                ("HOME", "/owner"),
                ("PATH", "/usr/bin:/bin:/owner/.local/bin"),
                ("LANG", "C"),
                ("GEMINI_PROFILE", "work")
            ])
        );
        let already = environment(daemon, &[], Some(Path::new("/usr/bin/agent")));
        assert_eq!(already, vars(&[("HOME", "/owner"), ("PATH", "/usr/bin:/bin"), ("LANG", "C")]));
    }
}
