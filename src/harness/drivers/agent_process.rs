//! The process of an agent outside the daemon (an ACP agent, Codex): its
//! executable, given only the environment it needs, in a process group of
//! its own that is stopped and reaped once its connection ends, and
//! contained as its driver says (`Containment`). `Launch` is the seam its
//! drivers start it through, so their tests start a scripted peer instead.
use super::DriverOutcome;
use crate::tools::confinement::Confinement;
use anyhow::{anyhow, Context, Result};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop, ProcessGroup};
use std::{
    ffi::{OsStr, OsString},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// What an agent always inherits from the daemon, besides what its entry's
/// `env` names: where it finds its own data and tools, and its locale. The
/// directory its executable is in joins `PATH`.
const AGENT_ENV: [&str; 7] = ["HOME", "PATH", "LANG", "TMPDIR", "USER", "LOGNAME", "SHELL"];
/// How long an agent whose stdin closed has to exit before its group is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// How long reaping a killed group may take.
const REAP_LIMIT: Duration = Duration::from_secs(5);
/// How much of what the agent writes to stderr is kept: the end of it.
const STDERR_TAIL: usize = 16 * 1024;
/// How much of the agent's stderr a failure's reason quotes: the end of it.
const QUOTED_STDERR: usize = 512;

/// What holds an agent's process besides its process group and the
/// environment it is given.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Containment<'a> {
    /// MiuMiu's profile for external agents (D2): the daemon's data root is
    /// out of its reach.
    Profile(&'a Confinement),
    /// Nothing of MiuMiu's: the agent runs its commands in a sandbox of its
    /// own, which cannot start inside `sandbox-exec` (Codex, O5, design
    /// §6.10). The agent reaches what the owner reaches, the daemon's data
    /// root included.
    OwnSandbox,
}

/// Starts an agent for one connection: the agent's process in the daemon, a
/// scripted peer in the tests.
#[async_trait::async_trait]
pub(crate) trait Launch: Send + Sync {
    /// The executable the agent starts from, or why it has none.
    fn executable(&self) -> std::result::Result<&Path, &str>;
    /// Starts the agent with `cwd` as its working directory, held by
    /// `containment`.
    async fn launch(&self, cwd: &Path, containment: Containment<'_>) -> Result<Launched>;
}

/// A started agent: what the client writes to it and reads from it, and the
/// process behind them.
pub(crate) struct Launched {
    pub stdin: Box<dyn futures::AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn futures::AsyncRead + Send + Unpin>,
    pub process: Box<dyn Stop>,
}

#[async_trait::async_trait]
pub(crate) trait Stop: Send {
    /// Once the connection is gone, and with it the agent's stdin: lets the
    /// agent exit, stops it if it does not, and returns the end of what it
    /// wrote to stderr.
    async fn stop(self: Box<Self>) -> String;
}

/// An agent the daemon starts, settled once at startup: where its command
/// resolves (or why it does not), its arguments, and its environment.
pub(crate) struct AgentProcess {
    executable: std::result::Result<PathBuf, String>,
    args: Vec<String>,
    environment: Vec<(OsString, OsString)>,
}

impl AgentProcess {
    /// Resolves `command`, to be started with `args`, and picks the agent's
    /// environment out of `daemon`, the daemon's own environment: the fixed
    /// variables and those named in `env`. `home` is the owner's home, whose
    /// `.local/bin` is searched after `PATH`.
    pub(crate) fn new(command: &str, args: Vec<String>, env: &[String], daemon: Vec<(OsString, OsString)>, home: Option<&Path>) -> Self {
        let path = daemon.iter().find(|(name, _)| name == "PATH").map(|(_, value)| value.as_os_str());
        let executable = resolve(command, path, home);
        let environment = environment(daemon.clone(), env, executable.as_deref().ok());
        Self { executable, args, environment }
    }
}

#[async_trait::async_trait]
impl Launch for AgentProcess {
    fn executable(&self) -> std::result::Result<&Path, &str> {
        self.executable.as_deref().map_err(String::as_str)
    }

    async fn launch(&self, cwd: &Path, containment: Containment<'_>) -> Result<Launched> {
        let executable = self.executable().map_err(|reason| anyhow!("{reason}"))?;
        // Either way the agent gets nothing of the daemon's environment but
        // its own variables.
        let mut command = match containment {
            Containment::Profile(confinement) => confinement.command(executable),
            Containment::OwnSandbox => {
                let mut bare = tokio::process::Command::new(executable);
                bare.env_clear();
                bare
            }
        };
        command
            .args(&self.args)
            .envs(self.environment.iter().map(|(name, value)| (name, value)))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut wrapped = CommandWrap::from(command);
        wrapped.wrap(ProcessGroup::leader()).wrap(KillOnDrop);
        let mut child = wrapped.spawn().context("cannot start the agent")?;
        let (stdin, stdout, stderr) = (child.stdin().take(), child.stdout().take(), child.stderr().take());
        let mut running = Running { child, reaped: false, tail: Arc::default(), drain: None };
        let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            Box::new(running).stop().await;
            anyhow::bail!("the agent's pipes are missing");
        };
        running.drain = Some(tokio::spawn(keep_tail(stderr, running.tail.clone())));
        Ok(Launched { stdin: Box::new(stdin.compat_write()), stdout: Box::new(stdout.compat()), process: Box::new(running) })
    }
}

/// A started agent. Dropped before it was stopped (its attempt's future was
/// dropped), it kills its group: the leader is not reaped yet, so the group's
/// id names no one else.
struct Running {
    child: Box<dyn ChildWrapper>,
    reaped: bool,
    tail: Arc<Mutex<Vec<u8>>>,
    drain: Option<tokio::task::JoinHandle<()>>,
}

#[async_trait::async_trait]
impl Stop for Running {
    /// Gives the agent `EXIT_GRACE` to finish, which it shows by letting go of
    /// stderr, then kills its whole group and reaps the leader. The group is
    /// killed before the leader is reaped, while the leader's pid (the
    /// group's id) is still reserved, and whether or not the agent exited:
    /// what it started lives on in the group, reparented away from the daemon,
    /// where waiting for the daemon's own children never sees it.
    async fn stop(mut self: Box<Self>) -> String {
        if let Some(drain) = self.drain.as_mut() {
            if tokio::time::timeout(EXIT_GRACE, drain).await.is_ok() {
                self.drain = None;
            }
        }
        let _ = self.child.start_kill();
        self.reaped = matches!(tokio::time::timeout(REAP_LIMIT, self.child.wait()).await, Ok(Ok(_)));
        if let Some(drain) = self.drain.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), drain).await;
        }
        let tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&tail).trim().to_owned()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.child.start_kill();
        }
    }
}

/// Reads `stderr` to its end, keeping only its last `STDERR_TAIL` bytes.
async fn keep_tail(mut stderr: impl tokio::io::AsyncRead + Unpin, tail: Arc<Mutex<Vec<u8>>>) {
    let mut buffer = [0u8; 4096];
    while let Ok(read) = stderr.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let mut kept = tail.lock().unwrap_or_else(|e| e.into_inner());
        kept.extend_from_slice(&buffer[..read]);
        let excess = kept.len().saturating_sub(STDERR_TAIL);
        kept.drain(..excess);
    }
}

/// Where `command` resolves: itself if absolute, else the first executable
/// file of that name on `path`, then in the owner's `~/.local/bin`, then
/// `/opt/homebrew/bin` and `/usr/local/bin`.
fn resolve(command: &str, path: Option<&OsStr>, home: Option<&Path>) -> std::result::Result<PathBuf, String> {
    let named = Path::new(command);
    if named.is_absolute() {
        return executable_file(named).then(|| named.to_owned()).ok_or_else(|| format!("{command} is not an executable file"));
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
        .ok_or_else(|| format!("{command} was not found on the daemon's PATH, in ~/.local/bin, /opt/homebrew/bin or /usr/local/bin"))
}

fn executable_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// The variables of `daemon` an agent inherits: `AGENT_ENV` and the names in
/// `extra`, with the directory of `executable` added to the end of `PATH`.
fn environment(daemon: Vec<(OsString, OsString)>, extra: &[String], executable: Option<&Path>) -> Vec<(OsString, OsString)> {
    let mut kept: Vec<(OsString, OsString)> = daemon
        .into_iter()
        .filter(|(name, _)| name.to_str().is_some_and(|name| AGENT_ENV.contains(&name) || extra.iter().any(|extra| extra == name)))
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

/// `outcome`, a failure quoting the end of what the agent wrote to stderr.
pub(super) fn quoting(outcome: DriverOutcome, stderr: &str) -> DriverOutcome {
    if stderr.is_empty() {
        return outcome;
    }
    let mut start = stderr.len().saturating_sub(QUOTED_STDERR);
    while !stderr.is_char_boundary(start) {
        start += 1;
    }
    let quote = |reason: String| format!("{reason}; the agent wrote: {}", &stderr[start..]);
    match outcome {
        DriverOutcome::NotStarted { reason } => DriverOutcome::NotStarted { reason: quote(reason) },
        DriverOutcome::Failed { reason } => DriverOutcome::Failed { reason: quote(reason) },
        DriverOutcome::NeedsReconciliation { reason } => DriverOutcome::NeedsReconciliation { reason: quote(reason) },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{
        confinement::{ProcessPolicy, SANDBOX_EXEC},
        sandbox::{ProtectedPath, Protection, Sandbox},
    };
    use futures::{AsyncReadExt as _, AsyncWriteExt as _};

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(name, value)| (OsString::from(name), OsString::from(value))).collect()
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
        assert!(resolve("missing-agent", Some(path), Some(&home)).unwrap_err().contains("was not found"));
        std::fs::write(tmp.path().join("plain"), "").unwrap();
        assert!(resolve(tmp.path().join("plain").to_str().unwrap(), None, None).is_err(), "a file that is not executable");
        assert!(resolve("bin/agent", Some(path), None).unwrap_err().contains("neither"));
    }

    /// An agent inherits its fixed variables and the configured names only, and
    /// its executable's directory joins the end of `PATH`.
    #[test]
    fn an_agent_inherits_its_variables_and_finds_its_own_directory() {
        let daemon = vars(&[("HOME", "/owner"), ("PATH", "/usr/bin:/bin"), ("LANG", "C"), ("OPENAI_API_KEY", "sk-secret"), ("GEMINI_PROFILE", "work")]);
        let kept = environment(daemon.clone(), &["GEMINI_PROFILE".into()], Some(Path::new("/owner/.local/bin/agy")));
        assert_eq!(kept, vars(&[("HOME", "/owner"), ("PATH", "/usr/bin:/bin:/owner/.local/bin"), ("LANG", "C"), ("GEMINI_PROFILE", "work")]));
        let already = environment(daemon, &[], Some(Path::new("/usr/bin/agent")));
        assert_eq!(already, vars(&[("HOME", "/owner"), ("PATH", "/usr/bin:/bin"), ("LANG", "C")]));
    }

    /// Under the real `sandbox-exec`, in either containment: the agent sees
    /// only the variables it is given, and once its stdin closes its whole
    /// process group is gone, a child it left running included. Under
    /// MiuMiu's profile it cannot read the daemon's data, nor start a sandbox
    /// of its own that denies by default (Codex's command sandbox is one: it
    /// fails with "sandbox_apply: Operation not permitted", design §1.9); in
    /// its own sandbox it can start one, and reads the daemon's data (the
    /// price the owner accepted, O5).
    #[tokio::test]
    async fn an_agent_sees_only_its_environment_and_its_group_is_reaped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (data, workspace, home) = (root.join("data"), root.join("workspace"), root.join("home"));
        for directory in [&data, &workspace, &home] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::write(data.join("config.json"), "the daemon's secret").unwrap();
        let agent = home.join("agent");
        // Prints its environment, what it read of the data root and what a
        // deny-by-default sandbox of its own ran, leaves a sleeping child
        // behind (off its stdout, which would stay open), and exits once its
        // stdin closes.
        let own_sandbox = format!("{SANDBOX_EXEC} -p '(version 1)(deny default)(allow process-exec)(allow file-read*)' /bin/echo nested-ok 2>&1");
        let script = format!(
            "#!/bin/sh\nsleep 300 >/dev/null 2>&1 &\necho \"child $!\"\nenv\ncat {} 2>&1 || echo refused\n{own_sandbox}\ncat >/dev/null\n",
            data.join("config.json").display()
        );
        std::fs::write(&agent, script).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sandbox = Sandbox::protecting(workspace.clone(), Default::default(), &[ProtectedPath::new(&data, Protection::DaemonOwned)], &[], ProcessPolicy::default()).unwrap();
        let daemon = vars(&[("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin:/bin"), ("OPENAI_API_KEY", "sk-secret"), ("GEMINI_PROFILE", "work")]);
        let launcher = AgentProcess::new(&agent.display().to_string(), Vec::new(), &["GEMINI_PROFILE".into()], daemon, None);
        let profile = sandbox.agent_confinement().unwrap();

        for (containment, confined) in [(Containment::Profile(&profile), true), (Containment::OwnSandbox, false)] {
            let Launched { mut stdin, mut stdout, process } = launcher.launch(&workspace, containment).await.unwrap();
            stdin.close().await.unwrap();
            drop(stdin);
            let mut printed = String::new();
            stdout.read_to_string(&mut printed).await.unwrap();
            process.stop().await;

            assert!(printed.contains("GEMINI_PROFILE=work") && printed.contains(&format!("PATH=/usr/bin:/bin:{}", home.display())), "{printed}");
            assert!(!printed.contains("sk-secret") && !printed.contains("OPENAI_API_KEY"), "{printed}");
            match confined {
                true => {
                    assert!(!printed.contains("the daemon's secret") && printed.contains("refused"), "{printed}");
                    assert!(!printed.contains("nested-ok") && printed.contains("sandbox_apply: Operation not permitted"), "{printed}");
                }
                false => assert!(printed.contains("the daemon's secret") && printed.contains("nested-ok"), "{printed}"),
            }
            // Killed with its group, the child is reaped by whoever adopted it.
            let child: i32 = printed.lines().find_map(|line| line.strip_prefix("child ")).unwrap().parse().unwrap();
            let alive = || nix::sys::signal::kill(nix::unistd::Pid::from_raw(child), None).is_ok();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while alive() && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!alive(), "the agent's child {child} outlived its group");
        }
    }
}
